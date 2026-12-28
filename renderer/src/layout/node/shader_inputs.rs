//! The `params` and `images` a config hands a shader: the `shader` node's, `effect.shader`'s and
//! `image.transition`'s.

use mlua::Value;

use super::animate::sorted_entries;
use super::prop::Prop;
use super::properties::Property;
use super::{LayoutError, expected, invalid, preview_for_error, preview_str, value_as_f32};
use crate::lua::luacats::spelled;

/// A uniform name and the numbers the config wrote; the compiled uniform's type and array length
/// decide how many reach the shader, and a different count is logged.
pub type ShaderParam = (String, Vec<f32>);

/// The most numbers one `params` entry takes: `vec4[1024]`, past any driver's uniform budget.
const MAX_PARAM_NUMBERS: usize = 4096;

/// A `shader`'s `params`, and a `transition`'s: [`parse_shader_params`].
pub(crate) struct Params;

spelled!(Params => format!("table<{}, {}|{}>", String::lua(), f32::lua(), Vec::<f32>::lua()));

impl Prop for Params {
    type Out = Vec<ShaderParam>;
    fn read(row: &Property, value: Option<&Value>) -> Result<Vec<ShaderParam>, LayoutError> {
        parse_shader_params(row.name, value.unwrap_or(&Value::Nil))
    }
}

/// Reads a table of names to values, sorted by name so the list is a value two runs can compare.
fn parse_named<T>(
    what: &str,
    value: &Value,
    expected: &str,
    read: impl Fn(&str, &str, &Value) -> Result<T, LayoutError>,
) -> Result<Vec<(String, T)>, LayoutError> {
    let table = match value {
        Value::Nil => return Ok(Vec::new()),
        Value::Table(table) => table,
        other => {
            return Err(invalid(what, format!("expected a table of {expected}, got {}", preview_for_error(other))));
        }
    };
    let read = |(name, value): (String, Value)| {
        let read = read(&name, &format!("{what}.{name}"), &value)?;
        Ok((name, read))
    };
    sorted_entries(what, "names", table)?.into_iter().map(read).collect()
}

/// A shader file at `path`, which must be absolute.
pub(super) fn absolute_shader(field: &str, path: &std::path::Path) -> Result<(), LayoutError> {
    let got = || preview_str(&path.to_string_lossy());
    path.is_absolute().then_some(()).ok_or_else(|| invalid(field, format!("expected an absolute path, got {}", got())))
}

/// `params = { softness = 0.1, tint = { 1, 0.5, 0, 1 } }`: uniform names to a number or a list of
/// up to [`MAX_PARAM_NUMBERS`] (ADR-0184, vectors ADR-0253, arrays ADR-0300).
pub(super) fn parse_shader_params(what: &str, value: &Value) -> Result<Vec<ShaderParam>, LayoutError> {
    // The shader ignores names it lacks.
    parse_named(what, value, "uniform names to a number or a list of numbers", |_, field, value| {
        let finite = |value: &Value| {
            value_as_f32(field, value)?
                .filter(|number| number.is_finite())
                .ok_or_else(|| expected(field, "a finite number", value))
        };
        match value {
            Value::Table(list) => {
                let len = list.raw_len();
                if !(1..=MAX_PARAM_NUMBERS).contains(&len) {
                    return Err(invalid(
                        field,
                        format!("expected 1 to {MAX_PARAM_NUMBERS} numbers, got a list of {len}"),
                    ));
                }
                let mut numbers = Vec::with_capacity(len);
                for index in 1..=len {
                    numbers.push(finite(&list.raw_get(index).map_err(|e| invalid(field, e.to_string()))?)?);
                }
                Ok(numbers)
            }
            scalar => Ok(vec![finite(scalar)?]),
        }
    })
}

/// A sampler name and the absolute path of the image behind it.
pub type ShaderImage = (String, String);

/// The most `images` one `shader` takes: GL ES guarantees 16 fragment texture units.
const MAX_SHADER_IMAGES: usize = 8;

/// A `shader`'s `images`: [`parse_shader_images`].
pub(crate) struct Images;

spelled!(Images => format!("table<{}, {}>", String::lua(), String::lua()));

impl Prop for Images {
    type Out = Vec<ShaderImage>;
    fn read(row: &Property, value: Option<&Value>) -> Result<Vec<ShaderImage>, LayoutError> {
        parse_shader_images(row.name, value.unwrap_or(&Value::Nil))
    }
}

/// `images = { normal = "/abs/normal.png" }`: names become GLSL identifiers, so they are checked here.
pub(super) fn parse_shader_images(what: &str, value: &Value) -> Result<Vec<ShaderImage>, LayoutError> {
    let out = parse_named(what, value, "sampler names to absolute paths", |name, field, value| {
        let Value::String(path) = value else {
            return Err(expected(field, "an absolute path", value));
        };
        if let Some(why) = sampler_name_error(name) {
            return Err(invalid(field, why));
        }
        let path = path.to_str().map_err(|e| invalid(field, e.to_string()))?;
        let path = crate::layout::node::prop::expand_tilde(field, &path)?;
        if !path.starts_with('/') {
            return Err(invalid(field, format!("expected an absolute path, got {}", preview_str(&path))));
        }
        // No GIF: an animated sampler has no frame tick. An animated WebP or PNG draws its first frame.
        let raster = std::path::Path::new(&path)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| ["png", "jpg", "jpeg", "webp"].iter().any(|allowed| e.eq_ignore_ascii_case(allowed)));
        if !raster {
            return Err(invalid(field, "expected a `.png`, `.jpg`, `.jpeg` or `.webp` file"));
        }
        Ok(path)
    })?;
    if out.len() > MAX_SHADER_IMAGES {
        return Err(invalid(what, format!("expected at most {MAX_SHADER_IMAGES} images")));
    }
    Ok(out)
}

/// GLSL ES 3.0 keywords and the builtins a sampler name would redefine.
const GLSL_RESERVED: &[&str] = &[
    "attribute",
    "bool",
    "break",
    "bvec2",
    "bvec3",
    "bvec4",
    "case",
    "centroid",
    "const",
    "continue",
    "default",
    "discard",
    "do",
    "else",
    "false",
    "float",
    "flat",
    "for",
    "highp",
    "if",
    "in",
    "inout",
    "int",
    "invariant",
    "isampler2D",
    "ivec2",
    "ivec3",
    "ivec4",
    "layout",
    "lowp",
    "mat2",
    "mat3",
    "mat4",
    "mediump",
    "out",
    "precision",
    "return",
    "sampler2D",
    "sampler3D",
    "samplerCube",
    "smooth",
    "struct",
    "switch",
    "true",
    "uint",
    "uniform",
    "uvec2",
    "uvec3",
    "uvec4",
    "varying",
    "vec2",
    "vec3",
    "vec4",
    "void",
    "while",
    "texture",
    "texelFetch",
    "mix",
    "min",
    "max",
    "clamp",
    "step",
    "smoothstep",
    "fract",
    "floor",
    "ceil",
    "mod",
    "abs",
    "sign",
    "pow",
    "exp",
    "log",
    "sqrt",
    "sin",
    "cos",
    "length",
    "dot",
    "cross",
    "normalize",
    "reflect",
];

/// Why `name` cannot be declared as `uniform sampler2D name` and `name_size` beside the prelude's
/// `u_*`, `mantle_*`, `v_uv` and `fragColor`, or `None`.
fn sampler_name_error(name: &str) -> Option<&'static str> {
    let mut chars = name.chars();
    let identifier = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !identifier || name.len() > 64 {
        return Some("expected a GLSL identifier of up to 64 letters, digits and `_`, not starting with a digit");
    }
    if name.starts_with("u_") || name.starts_with("mantle_") || name.starts_with("gl_") || name.contains("__") {
        return Some("`u_*`, `mantle_*`, `gl_*` and names with `__` are reserved");
    }
    if name.ends_with("_size") || matches!(name, "v_uv" | "fragColor" | "main") {
        return Some("`*_size` is another image's pixel size, and `v_uv`, `fragColor` and `main` are the prelude's");
    }
    if GLSL_RESERVED.contains(&name) {
        return Some("a GLSL keyword or builtin function cannot name a sampler");
    }
    None
}
