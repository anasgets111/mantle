//! Box-model and paint-adjacent value types.

use cursor_icon::CursorIcon;
use mlua::Value;

use super::prop::{keywords, within as row_within, within_range, within_value};
use super::*;
use crate::lua::luacats::lua_shape;

mod fill;
#[cfg(test)]
pub(crate) use fill::GradientStop;
pub(crate) use fill::{Background, BackgroundLayer, MAX_BACKGROUNDS, is_layer_list, layer_fill};
pub use fill::{Fill, Gradient, GradientShape, Mask, MaskSource};

mod effect;
#[cfg(test)]
pub(crate) use effect::{BackdropKeys, ShaderKeys, ShadowLayer};
pub use effect::{Blend, Effect, EffectShader, Shadow, Tone, parse_effect};
pub(crate) use effect::{EffectKeys, Effects, ShaderInput, ShadowMode, Shadows};
pub(super) use effect::{SHADOW_BLUR, SHADOW_REACH, TONE};

mod transform;
pub use transform::{
    Affine, IDENTITY_AFFINE, Transform, apply_affine, compose_affine, invert_affine, parse_transform,
    transformed_bounds,
};

/// `"NN%"` (`^\d+(\.\d+)?%$`) as `SizeMode::Percent` (ADR-0023).
pub(super) fn parse_percent(s: &str) -> Option<f32> {
    let digits = s.strip_suffix('%')?;
    let mut parts = digits.splitn(2, '.');
    let int_part = parts.next()?;
    if int_part.is_empty() || !int_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if let Some(frac_part) = parts.next()
        && (frac_part.is_empty() || !frac_part.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    digits.parse::<f32>().ok().map(|n| n / 100.0)
}

spelled!(SizeMode => "Length");

/// `width`/`height`: pixels within the row's range (ADR-0021), `"fill"`, or `"NN%"`. The map is a
/// [`super::resolve_declared`] result, so absent covers both omission and a signal resolving to `nil`.
impl Prop for SizeMode {
    type Out = SizeMode;
    fn read(row: &Property, value: Option<&Value>) -> Result<SizeMode, LayoutError> {
        let Some(value) = value else {
            return Ok(SizeMode::Content);
        };
        if let Some(n) = value_as_f32(row.name, value)? {
            return Ok(SizeMode::Pixels(within_value(row, n, value)?));
        }
        if let Value::String(s) = value {
            if &*s.as_bytes() == b"fill" {
                return Ok(SizeMode::Fill);
            }
            if let Ok(s_str) = s.to_str()
                && let Some(pct) = parse_percent(&s_str)
            {
                return Ok(SizeMode::Percent(pct));
            }
        }
        Err(invalid(
            row.name,
            format!(
                "expected a number, \"fill\", or a \"NN%\" string (Content sizing has no literal -- omit the property instead), got {}",
                preview_for_error(value)
            ),
        ))
    }
}

/// `margin`/`padding`/`border_width`: a number sets all four edges, a table each; an absent edge is
/// 0, and a row with a range bounds every edge. Parsed once per node per pass: `table.get` is
/// metamethod-aware, so every consumer reading it again would re-run `__index`, and two reads could
/// disagree about one child's margin. Those reads are plain Lua outside any signal, so
/// `LayoutPassBudget`, not ADR-0021's per-getter cap, bounds them.
pub(crate) struct NumberOrEdges;

spelled!(NumberOrEdges => format!("{}|{}", f32::lua(), EdgeInsets::lua()));

impl Prop for NumberOrEdges {
    type Out = EdgeInsets;
    fn read(row: &Property, value: Option<&Value>) -> Result<EdgeInsets, LayoutError> {
        let property = row.name;
        let Some(value) = value else {
            return Ok(EdgeInsets::default());
        };
        let insets = if let Some(n) = value_as_f32(property, value)? {
            EdgeInsets { top: n, right: n, bottom: n, left: n }
        } else {
            let Value::Table(table) = value else {
                return Err(invalid(
                    property,
                    format!("expected a number or a table, got {}", preview_for_error(value)),
                ));
            };
            EdgesInput::read(property, table)?.into_edges()
        };
        for n in [insets.top, insets.right, insets.bottom, insets.left] {
            row_within(row, n)?;
        }
        Ok(insets)
    }
}

keywords! {
    /// `corner_shape`: CSS's `corner-shape` names.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum CornerShape {
        Round,
        /// A quarter circle cut in, centred on the box's corner point.
        Scoop,
    }
}

/// `radius`: a number sets all four corners, a table each; an absent corner is 0, and the row's
/// range bounds every corner.
pub(crate) struct NumberOrCorners;

spelled!(NumberOrCorners => format!("{}|{}", f32::lua(), CornersInput::lua()));

impl Prop for NumberOrCorners {
    type Out = Radii;
    fn read(row: &Property, value: Option<&Value>) -> Result<Radii, LayoutError> {
        let property = row.name;
        let Some(value) = value else {
            return Ok(Radii::default());
        };
        let radii = if let Some(n) = value_as_f32(property, value)? {
            [n; 4]
        } else {
            let Value::Table(table) = value else {
                return Err(invalid(
                    property,
                    format!("expected a number or a table, got {}", preview_for_error(value)),
                ));
            };
            let c = CornersInput::read(property, table)?;
            [c.top_left, c.top_right, c.bottom_right, c.bottom_left].map(|r| r.unwrap_or(0.0))
        };
        for n in radii {
            row_within(row, n)?;
        }
        Ok(Radii(radii, 0.0, None))
    }
}

/// `radius` and `corner_smoothing`, the radius negated under `corner_shape = "scoop"`.
pub fn parse_radius(properties: &PropMap) -> Result<Radii, LayoutError> {
    let radius = fields::paint::radius.read(properties)?;
    let smoothing = fields::paint::corner_smoothing.read(properties)?;
    let scoop = fields::paint::corner_shape.read(properties)? == CornerShape::Scoop;
    if let Some(outline) = fields::paint::shape.read(properties)? {
        if !radius.is_zero() || smoothing > 0.0 || scoop {
            return Err(invalid("shape", "replaces radius, corner_shape and corner_smoothing; round it with corner"));
        }
        return Ok(Radii([0.0; 4], 0.0, Some(outline)));
    }
    if scoop {
        if smoothing > 0.0 {
            return Err(invalid(
                "corner_smoothing",
                "cannot combine with corner_shape = \"scoop\"; smoothing needs \"round\"",
            ));
        }
        return Ok(radius * -1.0);
    }
    Ok(Radii(radius.0, smoothing, None))
}

/// The range an overshooting easing is clamped into: the property table's `range`, else
/// `[0, 8192]`; `margin`, `spacing` and `line_spacing`, which no parser bounds, tween through negatives as `translate` does.
/// The tween clamps every numeric property, even those without a row range. `spacing`, icon
/// `size`, and `margin` accept negatives. `padding` takes the `[0, 8192]` range, though the solver
/// would absorb a negative: overflow is spelled with a negative `margin`, so padding only insets.
/// `snap_to_physical` bounds the coordinates that reach `wl_region`. Otherwise, give a row a range
/// only where a consumer refuses the value.
///
/// `radius` and `border_width` share the `8192` ceiling with `width`/`height`. It is femtovg's:
/// above roughly 8.4e6 `curve_divisions` (`path/cache.rs:911`) divides by `acos(1.0) == 0.0`, and
/// `inf as u32` becomes `u32::MAX`, so billions of iterations and tens of GB of vertices land on
/// the Wayland dispatch thread. Below zero, `radius = -4` silently squares
/// corners (`path.rs:458` treats under 0.1 as unrounded) and `border_width = -4` clamps to 0 and
/// clears paint alpha.
/// ponytail: femtovg 0.27's `curve_divisions` is unclamped; lift the ceiling once it clamps.
///
/// `font_size` alone floors at 1. A zero size gives the shaper a zero line height. Flooring in the
/// row rather than in a consumer covers the tween too, which clamps into this same range. Icon
/// `size` needs no floor: it becomes a `Measure::Square` and the painter takes its pixels from the
/// resolved box, so it never reaches a shaper.
pub(super) fn range_of(property: &str) -> (f32, f32) {
    if property == "scroll" {
        return (0.0, f32::MAX);
    }
    fields::range(property).unwrap_or(if matches!(property, "margin" | "spacing" | "line_spacing") {
        (-8192.0, 8192.0)
    } else {
        (0.0, 8192.0)
    })
}

/// What an absent key in `property`'s `{ x, y }` or edge table means: the identity for that
/// property.
pub(super) fn axis_default(property: &str) -> f32 {
    match property {
        "scale" => 1.0,
        "origin" => 0.5,
        _ => 0.0,
    }
}

/// `row`'s `{ x, y }` table, absent keys at [`axis_default`], both within its range.
fn xy(row: &Property, value: &Value) -> Result<(f32, f32), LayoutError> {
    let property = row.name;
    let Value::Table(table) = value else {
        return Err(invalid(property, format!("expected an {{ x, y }} table, got {}", preview_for_error(value))));
    };
    let Axes { x, y } = Axes::read(property, table)?;
    Ok((row_within(row, x.unwrap_or(axis_default(property)))?, row_within(row, y.unwrap_or(axis_default(property)))?))
}

// `translate`, `origin`: a per-axis pair, which `xy` reads as `(x, y)`.
lua_shape! {
    /// A missing axis takes the property's default.
    #[alias = "Axes"]
    pub(crate) struct Axes {
        x: Option<f32>,
        y: Option<f32>,
    }
}

impl Prop for Axes {
    type Out = (f32, f32);
    fn read(row: &Property, value: Option<&Value>) -> Result<(f32, f32), LayoutError> {
        let default = axis_default(row.name);
        value.map_or(Ok((default, default)), |value| xy(row, value))
    }
}

/// `scale`: one factor for both axes, or [`Axes`].
pub(crate) struct Scale;

spelled!(Scale => format!("{}|{}", f32::lua(), Axes::lua()));

impl Prop for Scale {
    type Out = (f32, f32);
    fn read(row: &Property, value: Option<&Value>) -> Result<(f32, f32), LayoutError> {
        let Some(value) = value else {
            return <Axes as Prop>::read(row, None);
        };
        match value_as_f32(row.name, value)? {
            Some(n) => Ok((within_value(row, n, value)?, n)),
            None => xy(row, value),
        }
    }
}

keywords! {
    /// Whether a node clips children to its box, lets `radius` shape the clip, or leaves them on
    /// the parent's. Rounded clipping needs an offscreen target and composite; a square clip is a
    /// free GPU scissor.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ClipShape {
        /// The node's rectangle with square corners.
        Box,
        /// The node's rounded shape, using the same arc as its background fill.
        Rounded,
        /// Nothing: children keep the parent's clip, so a wrapper does not cut their shadows.
        None,
    }
}

impl ClipShape {
    /// `clip` as declared; absent, a surface or a scroll viewport cuts to its box and any other
    /// node lets its children spill, as CSS `overflow: visible`.
    pub(crate) fn of(kind: &str, properties: &PropMap) -> Result<Self, LayoutError> {
        if properties.contains_key(fields::paint::clip.row.name) {
            return fields::paint::clip.read(properties);
        }
        // The buffer cuts a surface anyway; its box keeps every command, damage rect and layer inside it.
        let surface = fields::kind_bit(kind).is_some_and(|bit| bit & fields::SURFACES != 0);
        let scrolls = fields::flow::scroll.read(properties)?.is_some();
        Ok(if surface || scrolls { Self::Box } else { Self::None })
    }
}

// `None` means "not painted", the same absence `Fill` returns for a missing fill: an edge at
// width 0 needs no colour, and one with a colour at width 0 still paints nothing, so the drawing
// pass gets the same answer either way. The table form gives no per-edge default, so an absent edge
// takes `None` rather than an invented one.
lua_shape! {
    /// Per-edge colours.
    #[alias = "BorderColors"]
    #[derive(Debug, Clone, Copy, PartialEq, Default)]
    pub struct BorderColor {
        pub top: Option<Rgba>,
        pub right: Option<Rgba>,
        pub bottom: Option<Rgba>,
        pub left: Option<Rgba>,
    }
}

/// What a border is painted with: per-edge colours, or one gradient along the whole outline.
#[derive(Debug, Clone, PartialEq)]
pub enum BorderPaint {
    Edges(BorderColor),
    Gradient(Gradient),
}

impl Default for BorderPaint {
    fn default() -> Self {
        Self::Edges(BorderColor::default())
    }
}

/// `border_color`: one colour for every edge, [`BorderColor`], or a [`Gradient`] over the whole outline.
pub(crate) struct ColorOrEdges;

spelled!(ColorOrEdges => format!("{}|{}|{}", Rgba::lua(), BorderColor::lua(), Gradient::lua()));

impl Prop for ColorOrEdges {
    type Out = BorderPaint;
    fn read(row: &Property, value: Option<&Value>) -> Result<BorderPaint, LayoutError> {
        let property = row.name;
        let Some(value) = value else {
            return Ok(BorderPaint::default());
        };
        if let Value::String(s) = value {
            let color = Some(lua_hex_color(property, s)?);
            return Ok(BorderPaint::Edges(BorderColor { top: color, right: color, bottom: color, left: color }));
        }
        let Value::Table(table) = value else {
            return Err(invalid(property, format!("expected a string or a table, got {}", preview_for_error(value))));
        };
        // ponytail: a gradient spans the whole outline, so an edge's own gradient is refused; upgrade: clip each edge's band to its gradient.
        if table.contains_key("gradient").map_err(|e| invalid(property, e.to_string()))? {
            return Ok(BorderPaint::Gradient(Gradient::read(property, table)?));
        }
        BorderColor::read(property, table).map(BorderPaint::Edges)
    }
}

keywords! {
    /// `list.direction`: which of `row`'s or `column`'s layout a list borrows.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Direction {
        Vertical,
        Horizontal,
    }
}

impl Direction {
    /// The borrowed kind, rather than adding a third layout arm.
    pub fn kind(self) -> &'static str {
        match self {
            Direction::Vertical => "column",
            Direction::Horizontal => "row",
        }
    }
}

lua_shape! {
    /// A stroke around a box, `offset` px outside its edge (inside when negative), CSS `outline` with `outline-offset`.
    #[alias = "Ring"]
    struct RingInput {
        width: f32,
        color: Rgba,
        offset: Option<f32>,
    }
}

/// `ring`, `offset` defaulted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ring {
    pub width: f32,
    pub color: Rgba,
    pub offset: f32,
}

impl LuaType for Ring {
    fn lua() -> String {
        "Ring".into()
    }
    #[cfg(test)]
    fn classes(out: &mut Vec<String>) {
        RingInput::classes(out);
    }
}

/// `ring`: `None` when absent.
impl Prop for Ring {
    type Out = Option<Ring>;
    fn read(row: &Property, value: Option<&Value>) -> Result<Self::Out, LayoutError> {
        let table = match value {
            None => return Ok(None),
            Some(Value::Table(table)) => table,
            Some(value) => {
                return Err(invalid(row.name, format!("expected a table, got {}", preview_for_error(value))));
            }
        };
        let RingInput { width, color, offset } = RingInput::read(row.name, table)?;
        Ok(Some(Ring {
            width: within_range(row.name, SHADOW_BLUR, width)?,
            color,
            offset: within_range(row.name, SHADOW_REACH, offset.unwrap_or(0.0))?,
        }))
    }
}

/// `cursor`: CSS names such as `"pointer"`, `"text"`, `"grab"`, and resize edges, or `None`
/// for the default rule (ADR-0107; `layout::hit::cursor_under`). `cursor_icon` and
/// `wp_cursor_shape_v1` use the same names, so the compositor reads the config string directly.
pub(crate) struct Cursor;

spelled!(Cursor => "Cursor");

impl Prop for Cursor {
    type Out = Option<CursorIcon>;
    fn read(row: &Property, value: Option<&Value>) -> Result<Option<CursorIcon>, LayoutError> {
        let Some(value) = value else {
            return Ok(None);
        };
        let Value::String(name) = value else {
            return Err(invalid(row.name, format!("must be a cursor name string, got {}", preview_for_error(value))));
        };
        let name = name.to_str().map_err(|_| invalid(row.name, "must be UTF-8"))?;
        name.parse::<CursorIcon>().map(Some).map_err(|_| {
            invalid(row.name, format!("unknown cursor name {name:?}; the names are CSS's, like \"pointer\""))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::node::signal_lua;

    #[test]
    fn box_insets_read_scalar_and_edge_table() {
        let lua = mlua::Lua::new();
        for (name, field) in [("margin", &fields::common::margin), ("padding", &fields::common::padding)] {
            let read = |v: &str| field.read(&props_from_src(&lua, format!("return {{ kind = 'rect', {name} = {v} }}")));
            assert_eq!(
                read("{ top = 4, left = 2 }").unwrap(),
                EdgeInsets { top: 4.0, right: 0.0, bottom: 0.0, left: 2.0 },
                "{name}"
            );
            assert_eq!(read("10").unwrap(), EdgeInsets { top: 10.0, right: 10.0, bottom: 10.0, left: 10.0 }, "{name}");
            if name == "padding" {
                for value in ["-10", "{ left = -10 }"] {
                    assert!(
                        matches!(read(value), Err(LayoutError::InvalidProperty { property, .. }) if property == "padding"),
                        "padding {value}: negative is invalid"
                    );
                }
            } else {
                let negative = EdgeInsets { top: -10.0, right: -10.0, bottom: -10.0, left: -10.0 };
                assert_eq!(read("-10").unwrap(), negative, "a negative margin is accepted");
            }
        }
    }

    #[test]
    fn background_hex_forms_parse() {
        let lua = mlua::Lua::new();
        let byte = |b: u8| b as f32 / 255.0;
        for (hex, expected) in [
            ("#336699", Rgba { r: byte(0x33), g: byte(0x66), b: byte(0x99), a: 1.0 }),
            ("#33669980", Rgba { r: byte(0x33), g: byte(0x66), b: byte(0x99), a: byte(0x80) }),
            ("#FF0000", Rgba { r: 1.0, g: 0.0, b: 0.0, a: 1.0 }),
        ] {
            let props = props_from_src(&lua, format!("return {{ kind = 'rect', background = '{hex}' }}"));
            assert_eq!(
                fields::paint::background.read(&props).unwrap(),
                [(Fill::Color(expected), Blend::Normal)],
                "{hex}"
            );
        }
    }

    #[test]
    fn a_signal_nested_in_a_margin_edge_table_resolves_and_a_raising_one_names_the_edge() {
        let lua = signal_lua();
        let props = rect_props(&lua, "return { margin = { top = state('top', 4), left = 2 } }");
        let resolved = crate::layout::node::resolve_declared(&props, "rect", false, &lua).unwrap();
        assert_eq!(
            fields::common::margin.read(&resolved).unwrap(),
            fields::common::margin.read(&rect_props(&lua, "return { margin = { top = 4, left = 2 } }")).unwrap()
        );
        let props =
            rect_props(&lua, "return { margin = { top = state('boom', 0):map(function() error('boom') end) } }");
        let err = crate::layout::node::resolve_declared(&props, "rect", false, &lua).unwrap_err();
        assert!(matches!(&err, LayoutError::InvalidProperty { property, .. } if property == "margin.top"), "{err:?}");
    }
}
