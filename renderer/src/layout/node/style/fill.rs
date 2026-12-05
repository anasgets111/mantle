//! Colour and image fills: Lua input shapes, validation and resolved paint values.

use mlua::Value;

use super::Blend;
use crate::layout::node::prop::{Prop, keywords};
use crate::layout::node::{LayoutError, Property, Rgba, input, invalid, lua_hex_color, only_keys, preview_for_error};
use crate::lua::luacats::{LuaType, lua_shape, spelled};
use crate::lua::marshal::{number_word, out_of_range};

/// A box's fill: one colour, or a gradient across its box (ADR-0255).
#[derive(Debug, Clone, PartialEq)]
pub enum Fill {
    Color(Rgba),
    Gradient(Gradient),
}

/// Colour stops across a box, shared by `background` and `mask` (ADR-0255). Positions are
/// ascending fractions of the gradient line, radius or turn.
#[derive(Debug, Clone, PartialEq)]
pub struct Gradient {
    pub shape: GradientShape,
    pub stops: Vec<GradientStop>,
}

/// CSS's geometry: `angle` in degrees clockwise from the top.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GradientShape {
    /// Along `angle` through the centre, spanning the box so its corners take the end stops.
    Linear { angle: f32 },
    /// An ellipse from the centre out to the box's edges.
    Radial,
    /// Around the centre, starting at `angle`.
    Conic { angle: f32 },
}

/// `mask`: what multiplies the alpha of a node's paint and subtree (ADR-0255).
#[derive(Debug, Clone, PartialEq)]
pub struct Mask {
    pub source: MaskSource,
    /// Keep what the mask covers out instead of in: Qt's `invert`.
    pub invert: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MaskSource {
    Gradient(Gradient),
    /// An image file stretched over the box; only its alpha counts.
    Image(String),
    /// Alpha from an owned direct child, selected by its sibling-unique id.
    /// ponytail: participates in normal layout. Add a structural slot if out-of-flow masks are needed.
    Node(String),
}

pub(crate) type GradientStop = (f32, Rgba);

#[cfg(test)]
struct StopAlias;
#[cfg(test)]
spelled!(StopAlias => "GradientStop");

keywords! {
    #[derive(Clone, Copy)]
    enum GradientKind { Linear, Radial, Conic }
}

lua_shape! {
    #[alias = "Gradient"]
    struct GradientInput {
        gradient: GradientKind,
        angle: Option<f32>,
        stops: Vec<GradientStop> as Vec<StopAlias>,
    }
}

lua_shape! {
    #[alias = "Mask"]
    struct MaskInput {
        gradient: Option<GradientKind>,
        angle: Option<f32>,
        stops: Option<Vec<GradientStop>> as Option<Vec<StopAlias>>,
        source: Option<String>,
        node: Option<String>,
        invert: Option<bool>,
    }
}

impl Gradient {
    /// A gradient table as `background` and `border_color` take it.
    pub(super) fn read(property: &str, table: &mlua::Table) -> Result<Gradient, LayoutError> {
        GradientInput::read(property, table)?.into_gradient(property)
    }
}

impl GradientInput {
    fn into_gradient(self, property: &str) -> Result<Gradient, LayoutError> {
        let shape = match (self.gradient, self.angle) {
            (GradientKind::Linear, angle) => GradientShape::Linear { angle: angle.unwrap_or(180.0) },
            (GradientKind::Conic, angle) => GradientShape::Conic { angle: angle.unwrap_or(0.0) },
            (GradientKind::Radial, None) => GradientShape::Radial,
            (GradientKind::Radial, Some(_)) => return Err(invalid(property, "a \"radial\" gradient takes no `angle`")),
        };
        if let Some((at, _)) = self.stops.iter().find(|(at, _)| !(0.0..=1.0).contains(at)) {
            return Err(invalid(property, format!("stop positions {}", out_of_range(0, 1, number_word(at)))));
        }
        if self.stops.windows(2).any(|pair| pair[1].0 < pair[0].0) {
            return Err(invalid(property, "stop positions must be ascending"));
        }
        if self.stops.len() < 2 {
            return Err(invalid(property, "a gradient needs at least two stops"));
        }
        Ok(Gradient { shape, stops: self.stops })
    }
}

spelled!(Fill => "Color|Gradient");

/// A colour or gradient as `fill`, `stroke` and a `background` layer take it.
fn fill_of(property: &str, value: &Value) -> Result<Fill, LayoutError> {
    match value {
        Value::String(s) => Ok(Fill::Color(lua_hex_color(property, s)?)),
        Value::Table(table) => Ok(Fill::Gradient(Gradient::read(property, table)?)),
        _ => Err(invalid(
            property,
            format!("expected a hex colour or a gradient table, got {}", preview_for_error(value)),
        )),
    }
}

/// Path `fill` and `stroke`. Absent is `None`, not transparent black: it paints nothing, while
/// `#RRGGBBAA` with `AA = 00` remains an explicit transparent fill.
impl Prop for Fill {
    type Out = Option<Fill>;
    fn read(row: &Property, value: Option<&Value>) -> Result<Option<Fill>, LayoutError> {
        value.map(|value| fill_of(row.name, value)).transpose()
    }
}

// ponytail: 16 layers, each a full-box path fill; raise it with a measured budget.
pub(crate) const MAX_BACKGROUNDS: usize = 16;

/// `background`: one fill, or a list of layers, first on top like CSS and `shadows`. A layer is a
/// colour, a gradient or `{ fill = <colour|gradient>, blend = <mode> }`. Empty or absent draws nothing.
pub(crate) struct Background;

/// One layer of the list; the alias is hand-written in the stub header beside `Gradient`.
pub(crate) struct BackgroundLayer;

spelled!(BackgroundLayer => "BackgroundLayer");
spelled!(Background => format!("{}|{}", Fill::lua(), Vec::<BackgroundLayer>::lua()));

/// A `background` table that is a layer list, not a gradient: dense entries, or none at all.
pub(crate) fn is_layer_list(table: &mlua::Table) -> bool {
    table.raw_len() > 0 || table.is_empty()
}

/// One layer's fill, unwrapped from the `{ fill = .. }` form.
pub(crate) fn layer_fill(table: &mlua::Table) -> Option<Value> {
    table.contains_key("fill").unwrap_or(false).then(|| table.get("fill").unwrap_or(Value::Nil))
}

impl Prop for Background {
    type Out = Vec<(Fill, Blend)>;
    fn read(row: &Property, value: Option<&Value>) -> Result<Self::Out, LayoutError> {
        let Some(Value::Table(list)) = value.filter(|v| matches!(v, Value::Table(t) if is_layer_list(t))) else {
            return Ok(Fill::read(row, value)?.into_iter().map(|fill| (fill, Blend::Normal)).collect());
        };
        let len = input::array_len(row.name, list, MAX_BACKGROUNDS)?;
        (1..=len)
            .map(|i| {
                let name = format!("{}[{i}]", row.name);
                let layer: Value = list.raw_get(i).map_err(|e| invalid(&name, e.to_string()))?;
                match layer.as_table().and_then(|table| layer_fill(table).map(|inner| (table, inner))) {
                    Some((table, inner)) => {
                        only_keys(&name, table, &["fill", "blend"])?;
                        let blend = input::field::<Option<Blend>>(&name, table, "blend")?;
                        Ok((fill_of(&name, &inner)?, blend.unwrap_or_default()))
                    }
                    None => Ok((fill_of(&name, &layer)?, Blend::Normal)),
                }
            })
            .collect()
    }
}

impl LuaType for Gradient {
    fn lua() -> String {
        "Gradient".into()
    }
    #[cfg(test)]
    fn classes(out: &mut Vec<String>) {
        GradientInput::classes(out);
    }
}

impl LuaType for Mask {
    fn lua() -> String {
        "Mask".into()
    }
    #[cfg(test)]
    fn classes(out: &mut Vec<String>) {
        MaskInput::classes(out);
    }
}

/// `mask = { gradient = ..., stops = ... }` or `mask = { source = path }`, either with `invert`.
impl Prop for Mask {
    type Out = Option<Mask>;
    fn read(row: &Property, value: Option<&Value>) -> Result<Option<Mask>, LayoutError> {
        let property = row.name;
        let Some(value) = value else {
            return Ok(None);
        };
        let Value::Table(table) = value else {
            return Err(invalid(property, format!("expected a table, got {}", preview_for_error(value))));
        };
        Mask::from_table(property, table).map(Some)
    }
}

/// A shape field such as `effect.backdrop.mask`.
impl input::Input for Mask {
    fn from_value(property: &str, key: &str, value: &Value) -> Result<Option<Self>, LayoutError> {
        let Value::Table(table) = value else { return Ok(None) };
        Mask::from_table(&format!("{property}.{key}"), table).map(Some)
    }
}

impl Mask {
    fn from_table(property: &str, table: &mlua::Table) -> Result<Mask, LayoutError> {
        let MaskInput { gradient, angle, stops, source, node, invert } = MaskInput::read(property, table)?;
        let any_gradient = gradient.is_some() || angle.is_some() || stops.is_some();
        if let Some(id) = node {
            if source.is_some() || any_gradient || id.is_empty() {
                return Err(invalid(property, "name exactly one nonempty `node`, `source` or gradient"));
            }
            return Ok(Mask { source: MaskSource::Node(id), invert: invert.unwrap_or(false) });
        }
        let source = match (source, any_gradient) {
            (Some(_), true) | (None, false) => {
                return Err(invalid(property, "name exactly one of `source` or a gradient"));
            }
            (Some(path), false) if path.is_empty() => return Err(invalid(property, "`source` must not be empty")),
            (Some(path), false) => MaskSource::Image(super::super::prop::expand_tilde(property, &path)?),
            (None, true) => {
                let (Some(gradient), Some(stops)) = (gradient, stops) else {
                    return Err(invalid(property, "a mask gradient needs both `gradient` and `stops`"));
                };
                MaskSource::Gradient(GradientInput { gradient, angle, stops }.into_gradient(property)?)
            }
        };
        Ok(Mask { source, invert: invert.unwrap_or(false) })
    }
}

#[cfg(test)]
mod tests {
    use crate::layout::node::{LayoutError, fields, props_from_src};

    fn rejects<T: std::fmt::Debug>(result: Result<T, LayoutError>, name: &str, needle: &str) {
        let err = result.unwrap_err();
        assert!(
            matches!(&err, LayoutError::InvalidProperty { property, detail, .. } if property == name && detail.contains(needle)),
            "expected `{name}` naming {needle:?}, got {err:?}"
        );
    }

    /// femtovg's stop texture stops walking at the first stop past `1`, and paints nothing between
    /// two stops that run backwards, so both are refused rather than drawn wrong.
    #[test]
    fn gradient_stops_must_be_two_or_more_ascending_positions_in_the_unit_range() {
        let lua = mlua::Lua::new();
        let with = |stops: &str| {
            props_from_src(
                &lua,
                format!(r#"return {{ kind = "rect", background = {{ gradient = "linear", stops = {stops} }} }}"#),
            )
        };
        rejects(fields::paint::background.read(&with(r##"{ { 0, "#ffffff" } }"##)), "background", "at least two");
        rejects(
            fields::paint::background.read(&with(r##"{ { 0, "#ffffff" }, { 1.5, "#ffffff" } }"##)),
            "background",
            "[0, 1]",
        );
        rejects(
            fields::paint::background.read(&with(r##"{ { 0.6, "#ffffff" }, { 0.4, "#ffffff" } }"##)),
            "background",
            "ascending",
        );
        rejects(
            fields::paint::background.read(&with(r##"{ { 0, "white" }, { 1, "#ffffff" } }"##)),
            "background",
            "`#`",
        );
        rejects(
            fields::paint::background.read(&with(r##"{ "#ffffff", "#000000" }"##)),
            "background",
            "`stops[1]` must be [number, Color]",
        );
        rejects(fields::paint::background.read(&with("nil")), "background", "`stops`");
    }
}
