//! Renders `lua-meta/nodes.lua`, `lua-meta/surfaces.lua` and the docs' property tables from
//! the typed fields of `properties`, which the name check and the parsers read. The golden test
//! below is the only caller: `just stubs` rewrites, a stale file fails `cargo test`.
//!
//! A table shape inside a property is the `lua_shape!` stub of its parser's input declaration, in
//! its header's `{Name}` placeholder ([`NODE_SHAPES`]). Composite input types
//! supply their unions and projections beside their parsers.

use shared::DOCS_URL;

use crate::geometry::LogicalRect;
use crate::layout::node::Shape;
use crate::layout::node::melt::PartInput;
use crate::layout::node::prop::Keyword;
use crate::layout::node::properties::{ALL, Absent, BOX, KINDS, PLACED, Property, SURFACES, kind_doc, properties};
use crate::layout::node::shape::{AnchorInput, ShapeCommand};
use crate::layout::node::{
    Align, Animatable, AnimationSpec, Animations, Axes, BackdropKeys, Blend, BorderColor, CaretKeys, CornersInput,
    Easing, EdgesInput, EffectKeys, ExitBlock, Gradient, GradientStop, KeyframeInput, Mask, MaskSlots, MoveSpec,
    PathCommand, PopupAnchor, Ring, SelectionKeys, ShaderKeys, ShadowLayer, SpringConstants, TextRun, TransitionInput,
};
use crate::lua::luacats::{LuaType, union};

/// The input shapes [`NODES_HEADER`] names as `{Name}`, each supplied by its parser's type.
const NODE_SHAPES: [fn(&str) -> String; 28] = [
    fill::<PathCommand>,
    fill::<AnchorInput>,
    fill::<ShapeCommand>,
    fill::<PartInput>,
    fill::<Shape>,
    fill::<EdgesInput>,
    fill::<CornersInput>,
    fill::<BorderColor>,
    fill::<Axes>,
    fill::<BackdropKeys>,
    fill::<EffectKeys>,
    fill::<ShaderKeys>,
    fill::<ShadowLayer>,
    fill::<Ring>,
    fill::<CaretKeys>,
    fill::<SelectionKeys>,
    fill::<KeyframeInput>,
    fill::<SpringConstants>,
    fill::<TextRun>,
    fill::<TransitionInput>,
    fill::<Gradient>,
    fill::<Mask>,
    fill::<Easing>,
    fill::<AnimationSpec>,
    fill::<MoveSpec>,
    fill::<Animations>,
    fill::<ExitBlock>,
    fill::<MaskSlots>,
];

/// `header` with `T`'s stub at its `{Name}`, which must be there.
fn fill<T: LuaType>(header: &str) -> String {
    let at = format!("{{{}}}", T::lua());
    assert!(header.contains(&at), "the header has no `{at}` for its stub");
    let mut stub = Vec::new();
    T::classes(&mut stub);
    header.replace(&at, stub.concat().trim_end())
}

/// Choice sets the stubs name as an alias.
const ALIASES: [(&str, &[&str]); 3] =
    [("Align", Align::NAMES), ("Blend", Blend::NAMES), ("PopupAnchor", PopupAnchor::NAMES)];

/// Opens a docs page's generated property table; the table runs to [`END`].
const BEGIN: &str =
    "<!-- Generated from renderer/src/layout/node/properties.rs by `just stubs`: edit the table there. -->";
const END: &str = "<!-- End of the generated table. -->";

/// `row` -> `Row`.
pub(super) fn class(kind: &str) -> String {
    kind[..1].to_ascii_uppercase() + &kind[1..] + "Props"
}

/// `kind`'s docs page, without `.md`.
fn page(kind: &str) -> String {
    match kind {
        "row" | "column" => "nodes/row-column".to_string(),
        kind if kind_bit(kind) & SURFACES != 0 => format!("surfaces/{kind}"),
        kind => format!("nodes/{kind}"),
    }
}

fn kind_bit(kind: &str) -> u16 {
    crate::layout::node::properties::kind_bit(kind).expect("a node kind")
}

/// The row's LuaCATS type: its choices, by alias where one names them, then its field's type.
fn lua_type(row: &Property, alias: bool) -> String {
    let ty = (row.ty)();
    if row.choices.is_empty() {
        return ty;
    }
    let named = ALIASES.iter().find(|(_, choices)| alias && *choices == row.choices);
    let head = named.map_or_else(|| union(row.choices), |(name, _)| name.to_string());
    if ty.is_empty() { head } else { format!("{head}|{ty}") }
}

/// The row's `///` block as the stub's words and the docs table's cell: a `Book:` paragraph is the
/// cell, the rest the words, each paragraph joined onto one line. No `Book:` makes the cell the words.
fn docs(row: &Property) -> (String, String) {
    let mut words = Vec::new();
    let mut cell = None;
    for paragraph in row.doc.split("\n\n") {
        let line = paragraph.lines().map(str::trim).filter(|line| !line.is_empty()).collect::<Vec<_>>().join(" ");
        match line.strip_prefix("Book: ") {
            Some(book) => cell = Some(book.to_string()),
            None if !line.is_empty() => words.push(line),
            None => {}
        }
    }
    let words = words.join(" ");
    (cell.unwrap_or_else(|| words.clone()), words)
}

/// The docs' Default cell, `None` when there is none.
fn default_cell(absent: Absent) -> Option<String> {
    Some(match absent {
        Absent::Unset => return None,
        Absent::Required => "Required".to_string(),
        Absent::Number(n) => format!("`{n}`"),
        Absent::Bool(b) => format!("`{b}`"),
        Absent::Choice(name) => format!("`\"{name}\"`"),
        Absent::Lua(literal) => format!("`{literal}`"),
        Absent::Prose(text) => text[..1].to_ascii_uppercase() + &text[1..],
    })
}

/// `---@field` line: range and default first, then the row's own words.
fn field(row: &Property) -> String {
    let mut facts: Vec<String> = row.range.iter().map(|(low, high)| format!("`[{low}, {high}]`")).collect();
    match row.absent {
        Absent::Unset | Absent::Required => {}
        Absent::Prose(text) => facts.push(format!("default: {text}")),
        other => facts.push(format!("default {}", default_cell(other).expect("a value"))),
    }
    let mut words: Vec<String> = Vec::new();
    if row.absent == Absent::Required {
        words.push("Required.".to_string());
    }
    if !facts.is_empty() {
        let joined = facts.join(", ");
        words.push(joined[..1].to_ascii_uppercase() + &joined[1..] + ".");
    }
    let (_, doc) = docs(row);
    words.extend((!doc.is_empty()).then_some(doc));
    let optional = if row.absent == Absent::Required { "" } else { "?" };
    let words = if words.is_empty() { String::new() } else { format!(" {}", words.join(" ")) };
    format!("---@field {}{optional} {}{words}\n", row.name, lua_type(row, true))
}

/// The base classes the stubs declare and the rows each holds, by exact kinds.
const BASES: [(&str, u16); 3] = [("NodeBase", ALL), ("PlacedBase", PLACED), ("BoxBase", BOX)];

/// A kind's own rows: the ones its stub class declares and its page tables, after the base rows it
/// inherits.
fn own(kinds: u16) -> impl Iterator<Item = &'static Property> {
    properties().filter(move |row| row.kinds & kinds != 0 && BASES.iter().all(|(_, base)| row.kinds != *base))
}

/// `kind`'s `animate` field and the alias it names: only the properties `parse_animate` takes on
/// `kind`, plus `exit`, so a misspelled or foreign name is a type error as it is a pass error.
fn animate(kind: &str) -> (String, String) {
    let name = format!("{}Animations", class(kind).trim_end_matches("Props"));
    let keys: String = super::accepted_properties(kind)
        .into_iter()
        .filter(|property| crate::layout::node::animatable_name(kind, property, "animate").is_ok())
        .map(|property| format!("{property}?: Animation, "))
        .collect();
    let alias =
        format!("---@alias {name} {{ {keys}exit?: Exit, move?: MoveAnimation, [string]: \"no such property\" }}\n");
    let row = properties().find(|row| row.name == "animate" && row.kinds == ALL).expect("a common `animate` row");
    (alias, field(row).replacen(" Animations|", &format!(" {name}|"), 1))
}

fn render_stub(header: &str, kinds: &[&str]) -> String {
    let mut out = header.to_string();
    for kind in kinds {
        let bit = kind_bit(kind);
        let bases: Vec<&str> = BASES.iter().filter(|(_, base)| base & bit != 0).map(|(name, _)| *name).collect();
        let bases = bases.join(", ");
        let (alias, animate) = animate(kind);
        out.push_str(&format!("\n{alias}---@class {}: {bases}\n{animate}", class(kind)));
        own(bit).for_each(|row| out.push_str(&field(row)));
    }
    for kind in kinds {
        out.push('\n');
        let blurb = kind_doc(kind_bit(kind)).lines().map(str::trim).collect::<Vec<_>>().join(" ");
        if !blurb.trim().is_empty() {
            out.push_str(&format!("---{}\n", blurb.trim()));
        }
        out.push_str(&format!(
            "---[docs]({DOCS_URL}{}.html)\n---@param props {}\n---@return {}\nfunction {kind}(props) end\n",
            page(kind),
            class(kind),
            if kind_bit(kind) & SURFACES != 0 { "Surface" } else { "Node" }
        ));
    }
    out
}

/// `lua-meta/nodes.lua`.
fn nodes_lua() -> String {
    let percent: Vec<String> = (0..=100).map(|n| format!("\"{n}%\"")).collect();
    let mut header = NODES_HEADER.replace("{PERCENT}", &percent.join("|")).replace("{DOCS}", DOCS_URL);
    header = header.replace("{ALIGN}", &union(Align::NAMES)).replace("{BLEND}", &union(Blend::NAMES));
    header = header.replace("{EASING}", &union(&crate::layout::node::easing_names().collect::<Vec<_>>()));
    header = header.replace("{ANIMATABLE}", &Animatable::lua());
    header = header.replace("{GradientStop}", &GradientStop::lua());
    header = NODE_SHAPES.iter().fold(header, |header, fill| fill(&header));
    for (class, kinds) in BASES {
        let marker = format!("{{{class}}}");
        // `animate` is each kind's own: its keys are that kind's properties.
        let fields: String =
            properties().filter(|row| row.kinds == kinds && row.name != "animate").map(field).collect();
        header = header.replace(&marker, fields.trim_end());
    }
    render_stub(&header, &KINDS.iter().copied().filter(|kind| kind_bit(kind) & SURFACES == 0).collect::<Vec<_>>())
}

/// `lua-meta/surfaces.lua`.
fn surfaces_lua() -> String {
    let header = SURFACES_HEADER.replace("{POPUP_ANCHOR}", &union(PopupAnchor::NAMES));
    render_stub(
        &fill::<LogicalRect>(&header),
        &KINDS.iter().copied().filter(|kind| kind_bit(kind) & SURFACES != 0).collect::<Vec<_>>(),
    )
}

/// A doc string as a Markdown table cell: no `(ADR-NNNN)` pointers, which are history, and `|`
/// escaped, which GFM splits on even inside a code span.
fn cell(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find(" (ADR-") {
        out.push_str(&rest[..start]);
        rest = rest[start..].split_once(')').map_or("", |(_, after)| after);
    }
    out.push_str(rest);
    out.trim_end_matches('.').replace('|', "\\|")
}

/// The Markdown table of `rows`.
fn table<'a>(rows: impl Iterator<Item = &'a Property>) -> String {
    let mut out = "| Property | Type | Default | Behaviour |\n| :--- | :--- | :--- | :--- |\n".to_string();
    for row in rows {
        let range = row.range.map(|(low, high)| format!(", `[{low}, {high}]`")).unwrap_or_default();
        let (behaviour, _) = docs(row);
        out.push_str(&format!(
            "| `{}` | `{}`{range} | {} | {} |\n",
            row.name,
            cell(&lua_type(row, false).replace(", [string]: \"no such property\"", "")),
            default_cell(row.absent).unwrap_or_else(|| "None".to_string()),
            cell(&behaviour)
        ));
    }
    out
}

/// Every page with a generated table, and that table: the common rows, the box rows, then each
/// kind's own on its page.
fn doc_tables() -> Vec<(String, String)> {
    let mut pages = vec![
        ("nodes/index".to_string(), table(properties().filter(|row| row.kinds == ALL || row.kinds == PLACED))),
        ("guide/paint".to_string(), table(properties().filter(|row| row.kinds == BOX))),
    ];
    for kind in KINDS {
        let page = page(kind);
        if !pages.iter().any(|(listed, _)| *listed == page) {
            let kinds = KINDS.iter().filter(|other| self::page(other) == page).map(|other| kind_bit(other));
            let rows = table(own(kinds.fold(0, |mask, bit| mask | bit)));
            pages.push((page, rows));
        }
    }
    pages
}

/// `text` with the table between [`BEGIN`] and [`END`] replaced by `table`.
fn splice(path: &str, text: &str, table: &str) -> String {
    let fail = || panic!("{path} has no `{BEGIN}` ... `{END}` pair");
    let (head, rest) = text.split_once(BEGIN).unwrap_or_else(fail);
    let (_, tail) = rest.split_once(END).unwrap_or_else(fail);
    format!("{head}{BEGIN}\n{table}{END}{tail}")
}

#[test]
fn the_generated_node_stubs_match_what_is_checked_in() {
    let mut files =
        vec![("lua-meta/nodes.lua".to_string(), nodes_lua()), ("lua-meta/surfaces.lua".to_string(), surfaces_lua())];
    for (page, table) in doc_tables() {
        let path = format!("docs/{page}.md");
        let text = std::fs::read_to_string(format!("{}/../{path}", env!("CARGO_MANIFEST_DIR")))
            .unwrap_or_else(|err| panic!("{path}: {err}"));
        files.push((path.clone(), splice(&path, &text, &table)));
    }
    shared::check_generated(&files);
}

const NODES_HEADER: &str = r##"---@meta
-- The node kinds and their properties. Surface roles live in `surfaces.lua`.
--
-- GENERATED by `renderer/src/lua/nodes/stubs.rs` from the property table in
-- `renderer/src/layout/node/properties.rs`, which the engine's name check and parsers read. Do not
-- edit: change the table, run `just stubs` and commit what changes.
--
-- `Bound` in a union means the property also takes a signal, read again once it is written. It is
-- `userdata`, not `Signal`, so table payloads are not mistaken for signals. `id` and callbacks take
-- no signal; a property typed only `Bound` takes the handle itself. `[string]: "no such property"`
-- makes a misspelled key a type error.

---A node table, as one of the constructors below returns it. A class, so a `Surface` is not one;
---the index keeps a field set after construction legal.
---@class Node
---@field [string] any
---@alias Align {ALIGN}
---@alias Blend {BLEND} CSS `mix-blend-mode`, plus Apple's `plus_lighter` and `plus_darker`.
-- ponytail: copied from cursor-icon 1.2's `FromStr`, which exposes no list to derive it from; the
-- stub probe catches a name it refuses, not one missing here. Upgrade: derive once the crate lists them.
---@alias Cursor "default"|"pointer"|"text"|"not-allowed"|"grab"|"grabbing"|"move"|"crosshair"|"wait"|"progress"|"help"|"context-menu"|"cell"|"vertical-text"|"alias"|"copy"|"no-drop"|"zoom-in"|"zoom-out"|"all-scroll"|"col-resize"|"row-resize"|"n-resize"|"e-resize"|"s-resize"|"w-resize"|"ne-resize"|"nw-resize"|"se-resize"|"sw-resize"|"ew-resize"|"ns-resize"|"nesw-resize"|"nwse-resize" CSS cursor name (same as `wp_cursor_shape_v1`).
---@alias Edges {Edges}
---@alias Corners {Corners}
-- ponytail: whole percents only, so a fraction (`"12.5%"`) or one above `"100%"`, which the engine
-- accepts, is flagged. Upgrade: a pattern type, which LuaLS lacks.
---@alias Percent {PERCENT} `"NN%"` of the parent's box (the output's, on a panel).
---@alias Length number|"fill"|Percent Pixels `[0, 8192]`, the remaining space, or a percent.
---@alias Color string `"#RRGGBB"` or `"#RRGGBBAA"`. No shorthand or names.
---@alias BorderColors {BorderColors}
---@alias Axes {Axes}
---@alias BackdropEffect {BackdropEffect}
---@alias Effect {Effect}
---@alias EffectShader {EffectShader}
---@alias ShadowLayer {ShadowLayer}
---@alias Ring {Ring}
---@alias GradientStop {GradientStop} Position `[0, 1]` and colour. Positions ascend.
---@alias PathCommand {PathCommand}
---@alias ShapeAnchor {ShapeAnchor}
---@alias ShapePoint number|Percent|ShapeAnchor
---@alias ShapeCommand {ShapeCommand}
---@alias ShapePart {ShapePart}
---@alias Shape {Shape}
---@alias Gradient {Gradient} At least 2 stops. `angle` is degrees clockwise from the top: `"linear"` default `180`, `"conic"` default `0`, `"radial"` refuses it.
---@alias BackgroundLayer Color|Gradient|Bound|{ fill: Color|Gradient|Bound, blend?: Blend|Bound, [string]: "no such property" } First on top. `{ fill = .., blend = .. }` is the table form of a colour or gradient; `blend` defaults to `"normal"`.
---@alias Mask {Mask} Exactly one of a `Gradient`, an image `source` path (alpha only, stretched over the box), or `node` naming a direct child id (alpha in its laid-out position). `invert` swaps kept and cut.
---@alias EasingName {EASING} The `back` and `elastic` families overshoot, as does a Bezier `y` outside `[0, 1]`; the property's range clamps them.
---@alias Easing {Easing} A name, CSS `cubic-bezier` `{ x1, y1, x2, y2 }` with `x1`, `x2` in `[0, 1]`, or `{ steps = n }`, `n` in `[1, 1000]` (ADR-0151).
---@alias Keyframe {ANIMATABLE}|{Keyframe}
---@alias Spring {Spring}
---@alias Animation {Animation} A bare number is `duration`.
--- - `duration`: ms `[1, 60000]`, required unless `spring`. `easing` defaults to `"in_out_quad"`.
--- - `delay`: ms `[0, 60000]` before it starts; offsets a sequence once, not per loop (ADR-0153).
--- - `from`: start value when the node did not display the property last pass (a new node, or one that lacked it); otherwise the first value snaps (ADR-0146). Refused beside `keyframes`.
--- - `spring`: replaces `duration`, `easing`, `keyframes` and `loops`, which are refused beside it.
--- - `keyframes`: at least 2 values, no holes, at least one segment with time; walks instead of easing to the resolved value (ADR-0152). `loops` `[1, 10000]` or `"infinite"`, default `1`, only with `keyframes`. Bind `animate` to start or stop one. A first frame of `"current"` starts on the value on screen.
--- - `run`: a different number starts a new `keyframes` run, even mid-run with the same frames.
--- - `reversal`: how long an eased run takes when it turns back before arriving: `"shortened"` (default) in proportion to the ground covered, `"full"` the whole `duration` (ADR-0286). Refused beside `spring` and `keyframes`, and on `scroll`.
---@alias MoveAnimation {MoveAnimation} `animate.move`: eased timing for a matched node's changed layout position. A bare number is `duration`; a table requires `duration`. `from`, `keyframes`, `loops` and `spring` are refused.
---@alias Animations {Animations} Property name to animation, plus `move` and `exit`; each kind's `animate` field names its own, e.g. `RectAnimations`. Names the node does not accept, `z`, `column_span`, `row_span` and `animate` are refused. Numbers, percents, colours and numeric `Edges`/`Corners`/`Axes` tween against the same shape; anything else snaps.
---@alias Exit {Exit} `animate.exit`: timing as in `Animation` (`duration` or `spring` required once a target is named) plus `property = target` pairs the node eases to after a pass drops it (ADR-0150). A target starts from the shown value, or from the identity: `1` for `opacity`/`scale`, `0.5` for `origin`, alpha 0 for a colour, `0` otherwise.

{MaskSlots}

---[docs]({DOCS}nodes/index.html#common-properties)
---@class NodeBase
{NodeBase}
---@field [string] "no such property"

---Placement in a parent, which a surface root lacks.
---[docs]({DOCS}nodes/index.html#common-properties)
---@class PlacedBase
{PlacedBase}

---Box paint for `rect`, `row`, `column` and every surface role.
---[docs]({DOCS}guide/paint.html#box-properties)
---@class BoxBase
{BoxBase}

{TextRun}

{Caret}

{Selection}

{Transition}
"##;

const SURFACES_HEADER: &str = r##"---@meta
-- The four surface roles (ADR-0040), one constructor each. `shell.lua` returns the set, re-read on
-- every reload (ADR-0038). A root takes `rect`'s node and box properties but placement, plus its own topology.
--
-- GENERATED on `nodes.lua`'s terms. Structural fields, the ones without `Bound` (`id`, `layer`,
-- `anchor`, `output`, `namespace`, a popup's `parent`), refuse a `Signal`: they are read once per
-- evaluation (ADR-0216).

---A surface table, as one of the constructors below returns it: what `shell.lua` returns.
---@class Surface
---@field [string] any

{Rect}

---The modifier keys held on the seat's keyboard, as `on_key` and the pointer handlers receive them.
---@class Modifiers
---@field ctrl boolean
---@field shift boolean
---@field alt boolean
---@field super boolean

---What the compositor said of a scroll, as `on_wheel` and `on_wheel_x` receive it. A field it did not send is `nil`.
---@class WheelScroll
---@field source? "wheel"|"finger"|"continuous" What scrolled: a mouse wheel, fingers on a touchpad, or another device without steps, such as a trackpoint.
---@field inverted? boolean `true` when the motion of the hand is the reverse of `steps`, as under natural scrolling.

---A key release, as `on_key_release` receives it.
---@class KeyRelease
---@field name string The xkb keysym name the active layout gives the key: `"a"`, `"A"` with Shift, `"Return"`, `"Escape"`, `"space"`, `"Down"`, `"Page_Down"`, `"F5"`, `"KP_Enter"`. Case matters; the names `mantle input key` accepts.
---@field text? string What the key types, `nil` for a key that types nothing, such as Return, an arrow or any chord with Ctrl, Alt or Super (AltGr still types).
---@field modifiers Modifiers Held modifiers.

---A key press, as `on_key` receives it.
---@class KeyPress: KeyRelease
---@field repeat boolean `true` for an auto-repeat, not the first press.

---Files, links or text dropped from another app, as `on_drop` receives it.
---@class Drop
---@field files string[] The dropped local files as absolute paths, decoded from their `file://` URIs.
---@field uris string[] Every URI dropped, as sent: `file://` ones and links such as `https://`.
---@field text? string Dropped plain text, `nil` for a URI drop.
---@field rect Rect The `on_drop` node's surface-local box.
---@field pointer { x: number, y: number } Where the drop landed, node-local, unclamped.

---What `on_drag_out` offers another app: at least one of `files`, `uris` and `text`, as a copy.
---@class DragOut
---@field files? string[] Absolute paths, sent as `file://` URIs. Whether they exist is not checked.
---@field uris? string[] Links such as `https://`, each with a scheme, sent after the files.
---@field text? string Plain text, for receivers that take no files or links.
---@field on_end? fun(result: "dropped"|"cancelled") Runs once when the drag ends, even if the node is gone or the config reloaded.
---@alias PopupAnchor {POPUP_ANCHOR}
"##;
