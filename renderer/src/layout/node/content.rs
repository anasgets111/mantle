//! Leaf-node content value types: text, runs, fonts and captures. None affect the box model;
//! geometry types live beside them rather than here. [`paint_style`](super::paint_style()) reads
//! them once per node per pass.

use std::ops::Range;
use std::sync::Arc;

use mlua::Value;

use crate::text::shaping::{FontRun, Variations};
use crate::text::snap::LogicalRect;

use super::prop::{keywords, within_range};
use super::*;
use crate::lua::luacats::lua_shape;

/// A stretch of a `text`'s content drawn differently from the rest (ADR-0104): in the chain's
/// bold and/or italic face, underlined, struck through, or in its own colour. Ranges are bytes into the node's
/// `content` string, in order and non-overlapping, and `layout::scene` remaps them when a wrap or
/// an elide rewrites that string. A `text` whose content is one plain string has none.
#[derive(Debug, Clone, PartialEq)]
pub struct StyleRun {
    pub range: Range<usize>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub color: Option<Rgba>,
    /// What a press on this run hands the node's `on_link` (ADR-0106). Carried, never opened: the
    /// engine knows which run was pressed and nothing about URLs.
    pub href: Option<String>,
}

/// The bold/italic subset of `runs` in the form the shaper needs. Decorations and colour do not
/// change shaping, so contents differing only by them share a memo entry.
pub fn font_runs(runs: &[StyleRun]) -> Vec<FontRun> {
    runs.iter()
        .filter(|run| run.bold || run.italic)
        .map(|run| FontRun { range: run.range.clone(), bold: run.bold, italic: run.italic })
        .collect()
}

/// `text.content`: one string or notification-body-style runs (ADR-0104), joining run text and
/// preserving each run's style. The run shape is a body span minus `kind`, so text spans can stream
/// through; the caller filters image spans, which have no `text`.
///
/// Absent `content` is empty (ADR-0044 decision 1): before the first `StateSnapshot`, a capability
/// signal reads `nil`, and `run_startup_evaluation` runs before the poll loop drains one. A typo in
/// `content` therefore renders an empty node; `mantle.rescue` covers the important failures.
pub(crate) struct Content;

spelled!(Content => format!("{}|{}", String::lua(), Vec::<TextRun>::lua()));

lua_shape! {
    /// One styled stretch of `text.content` (ADR-0104). A notification body's text spans fit as-is;
    /// drop image spans, which have no `text` and are refused.
    #[class = "TextRun"]
    pub(crate) struct TextRun {
        /// Empty runs are skipped.
        text: String,
        /// Uses the family's bold face when fontconfig has one.
        bold: Option<bool>,
        /// Uses the family's italic face when fontconfig has one.
        italic: Option<bool>,
        /// Underline in the run's colour.
        underline: Option<bool>,
        /// Strike through in the run's colour, at the font's strikeout position.
        strikethrough: Option<bool>,
        /// Overrides the node's `foreground`.
        color: Option<Rgba>,
        /// Passed to the node's `on_link` when clicked; never opened by the engine (ADR-0106).
        href: Option<String>,
        /// A notification text span's, so one passes through.
        kind: Option<SpanKind>,
    }
}

keywords! {
    /// A [`TextRun`]'s `kind`: the notification span it may be.
    #[derive(Clone, Copy, PartialEq)]
    pub(crate) enum SpanKind {
        Text,
    }
}

impl Prop for Content {
    type Out = (String, Vec<StyleRun>);
    fn read(_: &Property, value: Option<&Value>) -> Result<(String, Vec<StyleRun>), LayoutError> {
        match value {
            None => Ok((String::new(), Vec::new())),
            Some(Value::String(s)) => Ok((checked_string("content", s)?, Vec::new())),
            Some(Value::Table(runs)) => parse_runs(runs),
            Some(other) => Err(invalid(
                "content",
                format!("expected a string or an array of runs, got {}", preview_for_error(other)),
            )),
        }
    }
}

fn parse_runs(runs: &mlua::Table) -> Result<(String, Vec<StyleRun>), LayoutError> {
    let mut content = String::new();
    let mut styles = Vec::new();
    for index in 1..=input::array_len("content", runs, MAX_ARRAY_ELEMENTS)? {
        let run: Value = runs.raw_get(index).map_err(|e| invalid("content", format!("run {index}: {e}")))?;
        let Value::Table(run) = run else {
            return Err(invalid("content", format!("run {index}: expected a table, got {}", preview_for_error(&run))));
        };
        let TextRun { text, bold, italic, underline, strikethrough, color, href, kind } = TextRun::read("", &run)
            .map_err(|error| match error {
                LayoutError::InvalidProperty { detail, .. } => invalid("content", format!("run {index}: {detail}")),
                other => other.under(&format!("content[{index}]")),
            })?;
        let href = href.filter(|href| !href.is_empty());
        let _ = kind;
        let [bold, italic, underline, strikethrough] =
            [bold, italic, underline, strikethrough].map(|on| on.unwrap_or(false));
        if text.is_empty() {
            continue;
        }
        let start = content.len();
        content.push_str(&text);
        if bold || italic || underline || strikethrough || color.is_some() || href.is_some() {
            styles.push(StyleRun { range: start..content.len(), bold, italic, underline, strikethrough, color, href });
        }
    }
    Ok((content, styles))
}

/// `capture.live` (ADR-0248, ADR-0263): frames per second in [0.001, 1000], `true` uncapped
/// (infinite), `false` or absent one-shot (`None`).
pub(crate) struct Live;

spelled!(Live => format!("{}|{}", bool::lua(), f32::lua()));

impl Prop for Live {
    type Out = Option<f32>;
    fn read(_: &Property, value: Option<&Value>) -> Result<Option<f32>, LayoutError> {
        match value {
            None | Some(Value::Boolean(false)) => Ok(None),
            Some(Value::Boolean(true)) => Ok(Some(f32::INFINITY)),
            Some(value) => match value_as_f32("live", value)? {
                Some(fps) if (0.001..=1000.0).contains(&fps) => Ok(Some(fps)),
                _ => {
                    let got = preview_for_error(value);
                    Err(invalid("live", format!("expected a boolean or frames per second in [0.001, 1000], got {got}")))
                }
            },
        }
    }
}

/// `capture.region` (ADR-0263): `{ x, y, width, height }` in the output's logical pixels, every
/// key required and within the row's range, the size positive.
pub(crate) struct Region;

spelled!(Region => LogicalRect::lua());

impl Prop for Region {
    type Out = Option<LogicalRect>;
    fn read(row: &Property, value: Option<&Value>) -> Result<Option<LogicalRect>, LayoutError> {
        let Some(value) = value else {
            return Ok(None);
        };
        let Value::Table(table) = value else {
            let got = preview_for_error(value);
            return Err(invalid("region", format!("expected an {{ x, y, width, height }} table, got {got}")));
        };
        let region = LogicalRect::read("region", table)?;
        for n in [region.x, region.y, region.width, region.height] {
            prop::within(row, n)?;
        }
        if region.width == 0.0 || region.height == 0.0 {
            return Err(invalid("region", "`width` and `height` must be positive"));
        }
        Ok(Some(region))
    }
}

keywords! {
    /// `TextAlign` places glyphs inside the node's box, unlike `align_h`, which places the node in its
    /// parent; it matters only when the box is wider than the measured text.
    ///
    /// Its own type rather than reusing [`super::Align`]: that carries `Stretch`, which would
    /// be meaningless here since a run of glyphs has no size to force.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub enum TextAlign {
        #[default]
        Start,
        Center,
        End,
    }
}

impl TextAlign {
    /// The x a line `width` wide starts at in `x0..x1`; `Start` and `End` follow `rtl` (ADR-0211).
    pub fn line_left(self, rtl: bool, x0: f32, x1: f32, width: f32) -> f32 {
        match (self, rtl) {
            (TextAlign::Center, _) => (x0 + x1 - width) / 2.0,
            (TextAlign::Start, false) | (TextAlign::End, true) => x0,
            (TextAlign::Start, true) | (TextAlign::End, false) => x1 - width,
        }
    }
}

/// `font`: the font family this node measures and paints in, as the config wrote it
/// (ADR-0144). Absent -- which is most nodes -- means the chain `fonts { ... }` declared.
///
/// A family name rather than a fixed set of roles, because a Nerd-Font-patched body family carries
/// the private-use icon block itself and always wins per-glyph fallback: no chain ordering reaches
/// a second family that also has those codepoints, so the node has to name one. The same mechanism
/// then covers a heading face or a monospaced readout without new IDL.
///
/// `Arc<str>` rather than `String`: this is cloned into a measurement cache key, a display-list
/// command and a paint call for every text node every pass, and the string is a theme constant
/// repeated across dozens of nodes.
///
/// The name is not validated here. Parsing sees the property, not the loaded font set -- and the
/// set is not fixed at parse time, since a family is resolved on first sight. An unresolvable name
/// draws in the declared chain and logs it once at `-vvv`, the same bargain `fonts { ... }` already
/// makes for a chain entry nothing on the system answers.
pub(crate) struct Font;

spelled!(Font => String::lua());

impl Prop for Font {
    type Out = Option<Arc<str>>;
    fn read(_: &Property, value: Option<&Value>) -> Result<Option<Arc<str>>, LayoutError> {
        let Some(value) = value else {
            return Ok(None);
        };
        let Value::String(s) = value else {
            return Err(invalid("font", format!("must be a family name string, got {}", preview_for_error(value))));
        };
        let family = checked_string("font", s)?;
        // An empty string is a config bug that would otherwise look like "no family named", and the
        // node would silently draw in the declared chain with nothing to point at.
        if family.is_empty() {
            return Err(invalid("font", "must be a family name, got an empty string"));
        }
        Ok(Some(Arc::from(family)))
    }
}

/// `text.font_variations`: OpenType axis tag to value, like CSS `font-variation-settings`.
pub(crate) struct FontVariations;

spelled!(FontVariations => format!("table<{}, {}>", String::lua(), f32::lua()));

/// More axes than any shipped variable font declares; bounds what one table puts in every cache key.
const MAX_AXES: usize = 64;

impl Prop for FontVariations {
    type Out = Variations;
    fn read(row: &Property, value: Option<&Value>) -> Result<Variations, LayoutError> {
        let table = match value {
            None | Some(Value::Nil) => return Ok(Variations::default()),
            Some(Value::Table(table)) => table,
            Some(other) => {
                return Err(invalid(
                    row.name,
                    format!("expected a table of axis tags, got {}", preview_for_error(other)),
                ));
            }
        };
        let mut out = Vec::new();
        for pair in table.pairs::<Value, Value>() {
            let (key, value) = pair.map_err(|e| invalid(row.name, e.to_string()))?;
            // Shaping clamps to the face's range and skips axes it lacks; only the tag's form is checked here.
            let tag = match &key {
                Value::String(s) => parley::setting::Tag::parse(&s.to_string_lossy()).map(|tag| tag.to_bytes()),
                _ => None,
            }
            .ok_or_else(|| {
                invalid(row.name, format!("keys are 4-character axis tags, got {}", preview_for_error(&key)))
            })?;
            let Ok(Some(number)) = value_as_f32(row.name, &value).map(|n| n.filter(|n| n.is_finite())) else {
                let field = format!("{}.{}", row.name, String::from_utf8_lossy(&tag));
                return Err(invalid(&field, format!("expected a finite number, got {}", preview_for_error(&value))));
            };
            if out.len() == MAX_AXES {
                return Err(invalid(row.name, format!("at most {MAX_AXES} axes")));
            }
            out.push((tag, number.to_bits()));
        }
        out.sort_unstable_by_key(|(tag, _)| *tag);
        Ok(out.into())
    }
}

keywords! {
    /// What to do with text too wide for its box. `"start"` and `"middle"` cut one line; under
    /// `wrap = "word"` they ellipsize the last kept line's end like `"end"`. All cut at grapheme
    /// boundaries in logical order.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub enum Elide {
        /// Let the clip cut it off.
        #[default]
        None,
        /// Drop trailing characters and finish with a single-character ellipsis.
        End,
        /// Drop leading characters and start with a single-character ellipsis.
        Start,
        /// Keep the start and end, with a single-character ellipsis between; the end gets the odd
        /// character.
        Middle,
    }
}

keywords! {
    /// Whether oversized text breaks onto another line. It composes with `elide`: `wrap = "word"`
    /// and `elide = "end"` fills the allowed lines, then ellipsizes the last one. The default,
    /// `None`, measures one line, so a fixed-width `text` reserves the height it paints.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub enum Wrap {
        /// One line, however long.
        #[default]
        None,
        /// Break at word boundaries, falling back to a glyph boundary for a word wider than the box.
        Word,
    }
}

/// `max_lines` is uncapped when absent or `0`; zero lets signal-driven values spell "absent"
/// because `Bound` cannot. Negatives error rather than being clamped, which would hide a sign
/// mistake in config arithmetic. It is consulted only under `wrap = "word"`, so setting both
/// unconditionally is safe.
pub(crate) struct MaxLines;

spelled!(MaxLines => f32::lua());

impl Prop for MaxLines {
    type Out = Option<usize>;
    fn read(row: &Property, value: Option<&Value>) -> Result<Option<usize>, LayoutError> {
        let Some(value) = value else {
            return Ok(None);
        };
        let n = value_as_f32(row.name, value)?
            .ok_or_else(|| invalid(row.name, format!("expected a number, got {}", preview_for_error(value))))?;
        if n < 0.0 {
            return Err(invalid(row.name, format!("must not be negative, got {}", marshal::number_word(n))));
        }
        Ok((n >= 1.0).then_some(n as usize))
    }
}

/// Each `caret` key's range, in px.
const CARET_PX: (f32, f32) = (0.0, 8192.0);

lua_shape! {
    /// A `textfield`'s caret bar.
    #[class = "Caret"]
    #[derive(Default)]
    pub(crate) struct CaretKeys {
        /// Default: the field's `foreground`.
        pub(crate) color: Option<Rgba>,
        /// Px, within `[0, 8192]`. Default: a sixteenth of `font_size`, rounded, at least `1`.
        pub(crate) width: Option<f32>,
        /// Px, or a fraction of the line height when `1` or less. Default: the whole line, centred.
        pub(crate) height: Option<f32>,
        /// Corner radius in px, within `[0, 8192]`. Default `0`.
        pub(crate) radius: Option<f32>,
    }
}

/// `textfield.caret`: `{ color, width, height, radius }`, absent keys unset.
pub(crate) struct Caret;

spelled!(Caret => CaretKeys::lua());

impl Prop for Caret {
    type Out = CaretKeys;
    fn read(row: &Property, value: Option<&Value>) -> Result<CaretKeys, LayoutError> {
        let table = match value {
            None => return Ok(CaretKeys::default()),
            Some(Value::Table(table)) => table,
            Some(value) => {
                return Err(invalid(row.name, format!("expected a table, got {}", preview_for_error(value))));
            }
        };
        let keys = CaretKeys::read(row.name, table)?;
        let within = |key: &str, n: Option<f32>| {
            n.map(|n| within_range(&format!("{}.{key}", row.name), CARET_PX, n)).transpose()
        };
        Ok(CaretKeys {
            color: keys.color,
            width: within("width", keys.width)?,
            height: within("height", keys.height)?,
            radius: within("radius", keys.radius)?,
        })
    }
}

lua_shape! {
    /// A `textfield`'s selection ink.
    #[class = "Selection"]
    #[derive(Default)]
    pub(crate) struct SelectionKeys {
        /// The highlight, used as given. Default: the field's `foreground` at 30% alpha.
        pub(crate) background: Option<Rgba>,
        /// The selected glyphs. Default: the field's text colour.
        pub(crate) foreground: Option<Rgba>,
    }
}

/// `textfield.selection`: `{ background, foreground }`, absent keys unset.
pub(crate) struct Selection;

spelled!(Selection => SelectionKeys::lua());

impl Prop for Selection {
    type Out = SelectionKeys;
    fn read(row: &Property, value: Option<&Value>) -> Result<SelectionKeys, LayoutError> {
        match value {
            None => Ok(SelectionKeys::default()),
            Some(Value::Table(table)) => SelectionKeys::read(row.name, table),
            Some(value) => Err(invalid(row.name, format!("expected a table, got {}", preview_for_error(value)))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Start` and `End` are the line's own reading direction (ADR-0211); `Center` is either way, and
    /// an odd-width box centres on its true half pixel.
    #[test]
    fn start_and_end_follow_a_lines_reading_direction() {
        assert_eq!(TextAlign::Start.line_left(false, 10.0, 90.0, 20.0), 10.0);
        assert_eq!(TextAlign::Start.line_left(true, 10.0, 90.0, 20.0), 70.0);
        assert_eq!(TextAlign::End.line_left(false, 10.0, 90.0, 20.0), 70.0);
        assert_eq!(TextAlign::End.line_left(true, 10.0, 90.0, 20.0), 10.0);
        assert_eq!(TextAlign::Center.line_left(true, 0.0, 15.0, 6.0), 4.5);
    }

    fn runs_content(lua: &mlua::Lua, src: &str) -> Result<(String, Vec<StyleRun>), LayoutError> {
        fields::text::content.read(&props_from_src(lua, format!(r#"return {{ kind = "text", content = {src} }}"#)))
    }

    #[test]
    fn an_array_of_runs_joins_their_text_and_keeps_where_each_styled_one_lies() {
        let lua = mlua::Lua::new();
        let (content, runs) = runs_content(
            &lua,
            r##"{ { text = "Alice" , bold = true }, { text = ": see " }, { text = "this", underline = true, color = "#ff0000" }, { text = "!" }, { text = "old", strikethrough = true }, { text = "?", italic = true } }"##,
        )
        .unwrap();
        assert_eq!(content, "Alice: see this!old?");
        assert_eq!(runs.len(), 4, "plain runs are text with no style entry of their own");
        assert_eq!(runs[0].range, 0..5);
        assert!(runs[0].bold && !runs[0].italic && !runs[0].underline && runs[0].color.is_none());
        assert_eq!(runs[1].range, 11..15);
        assert!(runs[1].underline && !runs[1].strikethrough);
        assert_eq!(runs[1].color, Some(Rgba { r: 1.0, g: 0.0, b: 0.0, a: 1.0 }));
        assert_eq!(runs[2].range, 16..19, "a strike-only run keeps its entry");
        assert!(runs[2].strikethrough && !runs[2].underline);
        assert!(runs[3].italic && !runs[3].bold, "an italic-only run keeps its entry");
    }

    /// ADR-0263: `live` is frames per second in [0.001, 1000]; `paint_cursor` a boolean.
    #[test]
    fn live_takes_frames_per_second_and_paint_cursor_a_boolean() {
        let lua = mlua::Lua::new();
        let props = props_from_src(&lua, r#"return { kind = "capture" }"#);
        assert_eq!(fields::capture::live.read(&props).unwrap(), None);
        assert!(!fields::capture::paint_cursor.read(&props).unwrap());

        let props = props_from_src(&lua, r#"return { kind = "capture", live = true, paint_cursor = true }"#);
        assert_eq!(fields::capture::live.read(&props).unwrap(), Some(f32::INFINITY));
        assert!(fields::capture::paint_cursor.read(&props).unwrap());

        let live = |src: &str| {
            fields::capture::live.read(&props_from_src(&lua, format!("return {{ kind = 'capture', live = {src} }}")))
        };
        assert_eq!(live("false").unwrap(), None);
        assert_eq!(live("60").unwrap(), Some(60.0));
        assert_eq!(live("1000").unwrap(), Some(1000.0));
        assert_eq!(live("0.001").unwrap(), Some(0.001));
        // 1 / 1e-20 seconds overflows `Duration`, which panics the request scheduler.
        for refused in ["0", "1e-20", "0.0009", "-5", "1001", r#""yes""#] {
            assert!(live(refused).is_err(), "{refused}");
        }
    }

    /// Lua iterates a table in no fixed order, so the axes are sorted for one table to key one entry.
    #[test]
    fn font_variations_sort_by_tag_and_refuse_a_bad_tag_or_value() {
        let lua = mlua::Lua::new();
        let read = |source: &str| {
            fields::typeface::font_variations
                .read(&props_from_src(&lua, format!("return {{ kind = \"text\", font_variations = {source} }}")))
        };
        assert!(read("nil").unwrap().is_empty());
        let axes = read("{ opsz = 24, FILL = 1, GRAD = -25 }").unwrap();
        assert_eq!(axes.iter().map(|(tag, _)| tag).collect::<Vec<_>>(), [b"FILL", b"GRAD", b"opsz"]);
        assert_eq!(f32::from_bits(axes[1].1), -25.0);
        for bad in ["{ FIL = 1 }", "{ FILLED = 1 }", "{ [1] = 1 }", "{ FILL = 0/0 }", "{ FILL = '1' }", "1"] {
            assert!(read(bad).is_err(), "{bad} must be refused");
        }
    }

    /// Zero is the uncapped spelling a `Bound` needs, since a signal has no way to be absent. A
    /// negative has no reading at all, and clamping one would swallow a sign slip in a config's
    /// own arithmetic.
    #[test]
    fn max_lines_treats_absent_and_zero_alike_and_refuses_a_negative() {
        let lua = mlua::Lua::new();
        assert_eq!(fields::text_flow::max_lines.read(&PropMap::default()).unwrap(), None);

        assert_eq!(
            fields::text_flow::max_lines
                .read(&props_from_src(&lua, r#"return { kind = "text", max_lines = 0 }"#))
                .unwrap(),
            None
        );

        assert_eq!(
            fields::text_flow::max_lines
                .read(&props_from_src(&lua, r#"return { kind = "text", max_lines = 2 }"#))
                .unwrap(),
            Some(2)
        );

        assert!(matches!(
            fields::text_flow::max_lines.read(&props_from_src(&lua, r#"return { kind = "text", max_lines = -1 }"#)).unwrap_err(),
            LayoutError::InvalidProperty { property, .. } if property == "max_lines"
        ));

        assert!(
            fields::text_flow::max_lines
                .read(&props_from_src(&lua, r#"return { kind = "text", max_lines = "two" }"#))
                .is_err()
        );
    }
}
