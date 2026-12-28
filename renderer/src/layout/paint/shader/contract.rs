//! The GLSL contract a config shader is compiled against (ADR-0184) and the assembly of its source.

use femtovg::ImageId;

/// Prepended to every config shader, and the whole of the contract a shader writes against
/// (ADR-0184). Kept here rather than asked of the config so that a shader is a mask and not a
/// pile of boilerplate, and so the sampling convention cannot drift between two of them.
pub(super) const PRELUDE: &str = r#"#version 300 es
precision highp float;

in vec2 v_uv;
out vec4 fragColor;

uniform float u_progress;
uniform vec2 u_size;
uniform float mantle_opacity;
uniform vec4 mantle_radii;
uniform vec4 mantle_reach;
uniform vec4 mantle_power;
uniform vec4 mantle_round;
// A `shape`'s contour as a polygon, two points to each element, or several closed loops each ended by
// a point at 1e9; `layout::node::shape::distance` mirrors it.
uniform vec4 mantle_shape[128];
uniform int mantle_shape_len;

vec2 mantle_shape_point(int i) {
    vec4 pair = mantle_shape[i / 2];
    return i % 2 == 0 ? pair.xy : pair.zw;
}

// Signed distance in logical px to the outline, negative inside; smoothed corners are superellipses (`mantle_power`).
float mantle_sdf(vec2 p) {
    if (mantle_shape_len > 0) {
        float nearest = 1e20;
        bool inside = false;
        vec2 a = mantle_shape_point(mantle_shape_len - 1);
        for (int i = 0; i < mantle_shape_len; i++) {
            vec2 b = mantle_shape_point(i);
            if (max(a.x, b.x) >= 1e9) {
                a = b;
                continue;
            }
            vec2 e = b - a;
            vec2 w = p - a;
            float t = dot(e, e) > 0.0 ? clamp(dot(w, e) / dot(e, e), 0.0, 1.0) : 0.0;
            nearest = min(nearest, dot(w - e * t, w - e * t));
            if ((a.y <= p.y) != (b.y <= p.y) && w.x < e.x * w.y / e.y) {
                inside = !inside;
            }
            a = b;
        }
        return inside ? -sqrt(nearest) : sqrt(nearest);
    }
    vec2 half_size = mantle_round.zw * 0.5;
    p -= mantle_round.xy + half_size;
    float e = p.x < 0.0 ? (p.y < 0.0 ? mantle_reach.x : mantle_reach.w) : (p.y < 0.0 ? mantle_reach.y : mantle_reach.z);
    float n = p.x < 0.0 ? (p.y < 0.0 ? mantle_power.x : mantle_power.w) : (p.y < 0.0 ? mantle_power.y : mantle_power.z);
    vec2 q = abs(p) - half_size + e;
    vec2 c = max(q, 0.0);
    float d = length(c) + min(max(q.x, q.y), 0.0) - e;
    if (n != 2.0 && max(q.x, q.y) > 0.0) {
        float l = pow(pow(c.x, n) + pow(c.y, n), 1.0 / n);
        d = (l - e) * pow(max(l, 1e-4), n - 1.0) / length(pow(max(c, 1e-4), vec2(n - 1.0)));
    }
    // A scoop's reach is negative: its circle, centred on the corner point, is cut out of the box, and
    // outside the box the nearest of it is the arc's ends.
    if (e < 0.0) {
        vec2 o = q - e;
        d = max(o.x, o.y) > 0.0 ? min(length(vec2(max(o.x - e, 0.0), o.y)), length(vec2(o.x, max(o.y - e, 0.0))))
                                : max(d, -e - length(o));
    }
    return d;
}
"#;

/// The transition's half of the contract, between [`PRELUDE`] and [`RENAME`].
///
/// `mantle_from`/`mantle_to` return the endpoint's colour at a node-space coordinate, or
/// `u_fill` outside the picture, which a tile (`u_tiled`) repeats over instead -- the engine has already applied each endpoint's `fit`, so a
/// shader never repeats that arithmetic and never disagrees with how the same image draws
/// ordinarily.
pub(super) const SAMPLERS: &str = r#"
precision highp sampler2D;
uniform sampler2D u_from;
uniform sampler2D u_to;
uniform vec4 u_from_rect;
uniform vec4 u_to_rect;
uniform vec4 u_fill;
uniform bool u_tiled;

vec4 mantle_sample(sampler2D tex, vec4 rect, vec2 uv) {
    vec2 local = (uv - rect.xy) / rect.zw;
    if (!u_tiled && (local.x < 0.0 || local.x > 1.0 || local.y < 0.0 || local.y > 1.0)) {
        return u_fill;
    }
    return texture(tex, local);
}

vec4 mantle_from(vec2 uv) { return mantle_sample(u_from, u_from_rect, uv); }
vec4 mantle_to(vec2 uv) { return mantle_sample(u_to, u_to_rect, uv); }
"#;

/// The `effect.shader` half of the contract, in place of [`SAMPLERS`] (ADR-0336). `u_input` is the
/// node's painted subtree, or the backdrop under it, in an offscreen that may reach past the box, so
/// `mantle_input` takes box coordinates as `mantle_from` does, `u_input_rect` placing the texture
/// in box fractions. `u_input_blurred` is the same pixels through `effect.backdrop`'s filters, or
/// `u_input` again without them. An offscreen image keeps its top row last, which the sample undoes.
/// Both fill the top-left of pooled textures, which `u_input_box` places and clamps to (ADR-0370).
pub(super) const INPUT: &str = r#"
precision highp sampler2D;
uniform sampler2D u_input;
uniform sampler2D u_input_blurred;
uniform vec4 u_input_rect;
uniform vec4 u_input_box;

vec4 mantle_read(sampler2D tex, vec2 uv) {
    vec2 local = (uv - u_input_rect.xy) / u_input_rect.zw;
    if (local.x < 0.0 || local.x > 1.0 || local.y < 0.0 || local.y > 1.0) {
        return vec4(0.0);
    }
    vec2 p = clamp(local * u_input_box.xy, u_input_box.zw, u_input_box.xy - u_input_box.zw);
    return texture(tex, vec2(p.x, 1.0 - p.y));
}

vec4 mantle_input(vec2 uv) { return mantle_read(u_input, uv); }
vec4 mantle_input_blurred(vec2 uv) { return mantle_read(u_input_blurred, uv); }
"#;

pub(super) const RENAME: &str = r#"
#define main mantle_effect
#line 1
"#;

/// Appended after the config's source, and the reason a config writes `void main()` and still
/// cannot get the node's `opacity` wrong (ADR-0184). The `#define` above renamed its entry point,
/// so this is the real one: it runs the effect, then applies the opacity the node inherited to the
/// premultiplied result -- all four channels, once, where the engine can guarantee it.
pub(super) const EPILOGUE: &str = r#"
#undef main
void main() {
    mantle_effect();
    // Rounded corners: antialiased by the outline's own slope.
    if (mantle_radii != vec4(0.0) || mantle_shape_len > 0) {
        float d = mantle_sdf(v_uv * u_size);
        fragColor *= 1.0 - smoothstep(-0.5 * fwidth(d), 0.5 * fwidth(d), d);
    }
    fragColor *= mantle_opacity;
}
"#;

/// The engine's own effect: a straight cross-dissolve, and what a `transition` with no `shader`
/// runs (ADR-0186). Written exactly as a config would write it, against the same contract and
/// through the same [`assemble`], so there is one sampling convention and not two.
///
/// Textures upload premultiplied (ADR-0184), so mixing them *is* the composite, and the
/// epilogue applies the node's opacity once afterwards.
pub(super) const FADE: &str = r#"
void main() {
    fragColor = mix(mantle_from(v_uv), mantle_to(v_uv), u_progress);
}
"#;

/// One quad covering the node's box, in clip space, with the node-space `v_uv` the prelude reads.
/// The engine owns the vertex stage so that a config shader is a fragment and nothing else.
pub(super) const VERTEX: &str = r#"#version 300 es
precision highp float;
layout(location = 0) in vec2 a_pos;
layout(location = 1) in vec2 a_uv;
out vec2 v_uv;
void main() {
    v_uv = a_uv;
    gl_Position = vec4(a_pos, 0.0, 1.0);
}
"#;

/// Which contract a program is assembled against; one file may serve more than one.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Variant {
    /// A `shader` node: only the `images` it names (ADR-0253).
    Plain,
    /// A transition: [`SAMPLERS`] (ADR-0184).
    Cross,
    /// An `effect.shader`: [`INPUT`] (ADR-0336).
    Input,
}

/// The whole source a config's file is compiled as: the contract, then the file at line 1, then the
/// engine's own `main`. An `effect.shader` has no `main` of the engine's: it replaces the content,
/// so there is no opacity to apply and no outline to cut.
pub(super) fn assemble(source: &str, variant: Variant, images: &[(&str, Option<ImageId>)]) -> String {
    match variant {
        Variant::Plain => format!("{PRELUDE}{}{RENAME}{source}{EPILOGUE}", sampler_declarations(images)),
        Variant::Cross => {
            format!("{PRELUDE}{SAMPLERS}{}{RENAME}{source}{EPILOGUE}", sampler_declarations(images))
        }
        Variant::Input => format!("{PRELUDE}{INPUT}{}\n#line 1\n{source}", sampler_declarations(images)),
    }
}

/// A sampler and its pixel size per `images` entry.
fn sampler_declarations(images: &[(&str, Option<ImageId>)]) -> String {
    let declared: String =
        images.iter().map(|(name, _)| format!("uniform sampler2D {name};\nuniform vec2 {name}_size;\n")).collect();
    if declared.is_empty() { declared } else { format!("\nprecision highp sampler2D;\n{declared}") }
}
