//! `textfield.mask_slots`: the templates a secure field draws per typed character, and the fade
//! between them. Lua builds every slot whatever was typed, so the scene is the same for any count;
//! paint alone picks which slots show `filled` and which shows `cursor` (ADR-0064).

use std::time::{Duration, Instant};

use mlua::{Lua, Table, Value};

use super::animate::parse_move;
use super::*;
use crate::lua::luacats::{fun, lua_shape};
use crate::lua::nodes::VirtualNode;

const MAX_SLOTS: u32 = 128;

/// A template's signature in the stubs; [`expand`] reads the value itself.
#[cfg_attr(not(test), expect(dead_code, reason = "read by the stub golden, a test"))]
struct Template;

spelled!(Template => fun(&[("index", i64::lua)], Some((VirtualNode::lua, false))));

lua_shape! {
    /// The slots a `secure_submit` field shows instead of `mask_character`. Every template runs for
    /// every slot, typed into or not, and may use only size, spacing, paint, transform and
    /// `animate` properties of `rect`, `row`, `column`, `text` and `path`, 64 nodes at most.
    #[shared = "MaskSlots"]
    pub(crate) struct MaskSlots {
        /// How many slots, `[1, 128]`. Past it every slot stays lit and typing continues.
        pub(crate) max: u32,
        /// The `rect`, `row` or `column` holding the slots, without `children`. Default: a wrapping `row` as wide as the field.
        pub(crate) layout: Value as Option<VirtualNode>,
        /// Slot `index`, always drawn: a `rect`, whose box and transform the other two share.
        pub(crate) empty: Value as Template,
        /// Drawn over `empty` once the slot's character is typed.
        pub(crate) filled: Value as Template,
        /// Drawn over the slot the next character fills, while the field has the keyboard.
        pub(crate) cursor: Value as Option<Template>,
        /// How `filled` comes and goes as characters do, `delay` and `duration` together 1000 ms at most. Default: at once.
        pub(crate) fade: Value as Option<MoveSpec>,
    }
}

impl Prop for MaskSlots {
    type Out = Option<MaskSlots>;
    fn read(row: &Property, value: Option<&Value>) -> Result<Self::Out, LayoutError> {
        let Some(table) = optional_table(row.name, "a table", value)? else { return Ok(None) };
        let slots = MaskSlots::read(row.name, table)?;
        prop::within_range("mask_slots.max", (1.0, MAX_SLOTS as f32), slots.max as f32)?;
        slots.style()?;
        Ok(Some(slots))
    }
}

/// What paint needs of a field's `mask_slots`; the templates are its child nodes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SlotStyle {
    max: usize,
    pub cursor: bool,
    fade: Option<MoveSpec>,
}

impl MaskSlots {
    pub(super) fn style(&self) -> Result<SlotStyle, LayoutError> {
        let fade = (!self.fade.is_nil()).then(|| parse_move("mask_slots.fade", &self.fade)).transpose()?;
        if fade.is_some_and(|fade| fade.delay + fade.duration > MAX_FADE) {
            return Err(invalid("mask_slots.fade", "`delay` and `duration` must add up to 1000 ms or less"));
        }
        Ok(SlotStyle { max: self.max as usize, cursor: !self.cursor.is_nil(), fade })
    }
}

fn copied(lua: &Lua, table: &Table) -> Result<Table, LayoutError> {
    let copy = lua.create_table().map_err(failed)?;
    table.for_each(|key: Value, value: Value| copy.raw_set(key, value)).map_err(failed)?;
    Ok(copy)
}

fn failed(error: mlua::Error) -> LayoutError {
    invalid("", crate::lua::describe(&error))
}

/// `properties` with the slots built as the field's one child: `layout` holding every `empty`, each
/// ending in its `filled` and `cursor`. Runs inside the field's resolve, so once per resolve and
/// never for a key.
pub(crate) fn expand(raw: &PropMap, mut properties: PropMap, lua: &Lua) -> Result<PropMap, LayoutError> {
    if let Some(Value::Table(table)) = properties.get("mask_slots") {
        // Once and raw: paint reads it again, and must find the templates the scene was built from.
        let copy = copied(lua, table)?;
        properties.insert("mask_slots", Value::Table(copy));
    }
    let Some(slots) = fields::textfield::mask_slots.read(&properties)? else { return Ok(properties) };
    if !raw.contains_key("secure_submit") {
        return Err(invalid("mask_slots", "needs `secure_submit`: a plain field shows its text"));
    }
    if let Some(name) = ["mask_character", "placeholder"].iter().find(|name| raw.contains_key(*name)) {
        return Err(invalid("mask_slots", format!("replaces `{name}`; set one of them")));
    }
    let build = |template: &Value, index: u32| match template {
        Value::Function(template) => match template.call::<Value>(index).map_err(failed)? {
            Value::Table(node) => admit(lua, &node, &mut { MAX_NODES }),
            other => Err(expected("", "the function to return a node table", &other)),
        },
        other => Err(expected("", "a function of the slot's index", other)),
    };
    let children = lua.create_table().map_err(failed)?;
    for index in 1..=slots.max {
        let slot = build(&slots.empty, index).map_err(|e| e.under("mask_slots.empty"))?;
        if !is_kind(&slot, "rect")? {
            return Err(invalid("mask_slots.empty", "must return a `rect`, which the other templates are laid over"));
        }
        let own = match slot.raw_get::<Value>("children").map_err(failed)? {
            Value::Table(own) => own,
            _ => lua.create_table().map_err(failed)?,
        };
        for (name, template) in [("mask_slots.filled", &slots.filled), ("mask_slots.cursor", &slots.cursor)] {
            if name == "mask_slots.filled" || !template.is_nil() {
                own.raw_push(build(template, index).map_err(|e| e.under(name))?).map_err(failed)?;
            }
        }
        slot.raw_set("children", own).map_err(failed)?;
        children.raw_push(slot).map_err(failed)?;
    }
    let layout = match &slots.layout {
        Value::Nil => lua.load(r#"{ kind = "row", width = "fill", wrap = true }"#).eval().map_err(failed)?,
        Value::Table(layout) if !layout.contains_key("children").unwrap_or(true) => {
            admit(lua, layout, &mut 1).map_err(|e| e.under("mask_slots.layout"))?
        }
        other => return Err(expected("mask_slots.layout", "a `rect`, `row` or `column` without `children`", other)),
    };
    layout.raw_set("children", children).map_err(failed)?;
    properties.insert("children", Value::Table(lua.create_sequence_from([layout]).map_err(failed)?));
    Ok(properties)
}

/// Most nodes one template may return: paint builds all of them for every slot on every frame.
const MAX_NODES: usize = 64;

/// Longest `fade`, its `delay` included: how long one key keeps the surface painting.
const MAX_FADE: Duration = Duration::from_secs(1);

const SLOT_KINDS: [&str; 5] = ["rect", "row", "column", "text", "path"];

/// What a node inside `mask_slots` may set. An allowlist, so a new property is refused until someone
/// checks it: no handle or callback the engine reports through, nothing that loads a file when first
/// painted, and nothing that reaches the compositor.
#[rustfmt::skip]
const SLOT_PROPERTIES: &[&str] = &[
    "width", "height", "max_width", "max_height", "min_width", "min_height", "margin", "padding", "align_h", "align_v",
    "column_span", "row_span", "visible", "opacity", "z", "scale", "rotate", "translate", "origin", "shadows", "blend",
    "animate", "background", "radius", "corner_shape", "corner_smoothing", "shape", "border_color", "border_width",
    "border_dash", "border_dash_offset", "ring", "shadow_mode", "clip", "children", "spacing", "homogeneous", "wrap",
    "line_spacing", "content", "font", "font_size", "line_height", "letter_spacing", "font_weight", "italic",
    "font_variations", "foreground", "text_align", "max_lines", "elide", "commands", "fill", "stroke", "stroke_width",
    "stroke_cap", "stroke_join", "taper_start", "taper_end", "trim_start", "trim_end", "trim_axis", "stroke_dash",
    "stroke_dash_offset", "shift",
];

fn is_kind(node: &Table, kind: &str) -> Result<bool, LayoutError> {
    Ok(
        matches!(node.raw_get::<Value>("kind").map_err(failed)?, Value::String(name) if name.as_bytes() == kind.as_bytes()),
    )
}

/// `node` and everything in it, of which `left` more may follow, refusing what could tell Lua, a file or
/// the compositor what was typed. The answer holds for good: it is a raw copy, so no `__index` and no
/// later write to the config's own tables reaches the scene. Nothing in a slot ever leaves with an
/// `animate.exit`, which would keep drawing it at full strength.
fn admit(lua: &Lua, node: &Table, left: &mut usize) -> Result<Table, LayoutError> {
    *left = left.checked_sub(1).ok_or_else(|| invalid("", format!("more than {MAX_NODES} nodes in one template")))?;
    let node = copied(lua, node)?;
    let raw = |name| node.raw_get::<Value>(name).map_err(failed);
    let mut allowed = false;
    for kind in SLOT_KINDS {
        allowed |= is_kind(&node, kind)?;
    }
    if !allowed {
        return Err(expected("", &format!("a node of kind {}", SLOT_KINDS.join(", ")), &raw("kind")?));
    }
    let mut names = keys(&node)?;
    names.retain(|name| name != "kind" && name != crate::lua::nodes::SITE);
    match raw("animate")? {
        Value::Nil => {}
        Value::Table(animate) => {
            // An entry animates a property the node never declares, so its name counts as declared.
            let animate = copied(lua, &animate)?;
            names.extend(keys(&animate)?.into_iter().filter(|name| name != "move"));
            node.raw_set("animate", animate).map_err(failed)?;
        }
        other => return Err(expected(".animate", "a literal table inside `mask_slots`", &other)),
    }
    names.sort_unstable();
    if let Some(name) = names.iter().find(|name| !SLOT_PROPERTIES.contains(&name.as_str())) {
        let only = "not allowed inside `mask_slots`, which takes only size, spacing, paint, transform and `animate`";
        return Err(invalid(&format!(".{name}"), only));
    }
    match raw("children")? {
        Value::Nil => {}
        Value::Table(children) => {
            let copy = lua.create_table().map_err(failed)?;
            let children = crate::lua::marshal::list_entries(&children).map_err(|e| invalid(".children", e))?;
            for (index, child) in (1..).zip(children) {
                let at = format!(".children[{index}]");
                let Value::Table(child) = child else { return Err(expected(&at, "a node table", &child)) };
                copy.raw_push(self::admit(lua, &child, left).map_err(|e| e.under(&at))?).map_err(failed)?;
            }
            node.raw_set("children", copy).map_err(failed)?;
        }
        other => return Err(expected(".children", "a literal table inside `mask_slots`", &other)),
    }
    Ok(node)
}

/// `table`'s keys, one that is not a string by its preview, which no property is named.
fn keys(table: &Table) -> Result<Vec<String>, LayoutError> {
    let name = |key: Value| key.as_string().map_or_else(|| preview_for_error(&key), |key| key.to_string_lossy());
    table.pairs::<Value, Value>().map(|pair| Ok(name(pair.map_err(failed)?.0))).collect()
}

/// How much of a slot's `filled` shows, on its way to `lit` from the level it showed at `since`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SlotLevel {
    pub shown: f32,
    lit: bool,
    from: f32,
    /// `None` once it has arrived.
    since: Option<Instant>,
}

/// Every slot's level. It lives beside the secret buffer and is wiped with it, and no Lua value or scene
/// node ever holds it.
#[derive(Debug, Default)]
pub struct SlotLevels(pub Vec<SlotLevel>);

impl SlotLevels {
    /// Moves every slot toward `typed` lit ones. Returns whether one is still on its way.
    pub fn step(&mut self, typed: usize, style: &SlotStyle, now: Instant) -> bool {
        // The most there can be, so no growth ever leaves a copy behind.
        self.0.resize(MAX_SLOTS as usize, SlotLevel::default());
        let mut moving = false;
        for (index, slot) in self.0.iter_mut().enumerate() {
            let lit = index < typed.min(style.max);
            if slot.lit != lit {
                *slot = SlotLevel { lit, from: slot.shown, since: Some(now), ..*slot };
            }
            let progress = slot.since.zip(style.fade).and_then(|(since, fade)| fade.progress(now - since));
            if progress.is_none() {
                slot.since = None;
            }
            moving |= progress.is_some();
            let to = if slot.lit { 1.0 } else { 0.0 };
            slot.shown = progress.map_or(to, |progress| (slot.from + (to - slot.from) * progress).clamp(0.0, 1.0));
        }
        moving
    }

    /// Overwrites every level, then forgets them.
    pub fn wipe(&mut self) {
        // `Some`, because a `None` may leave the old instant's bytes behind it.
        self.0.fill(SlotLevel { since: Some(Instant::now()), ..SlotLevel::default() });
        // The allocation is freed or reused next, so without this the writes could be dropped as dead.
        std::hint::black_box(&mut self.0);
        self.0.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::node::properties::{KINDS, properties};
    use crate::layout::scene::{LogicalSize, Scene};
    use crate::text::shaping::ShapingHandle;

    fn laid_out(field: &str) -> Result<(), String> {
        static SHAPING: std::sync::LazyLock<ShapingHandle> = std::sync::LazyLock::new(ShapingHandle::spawn);
        let lua = Lua::new();
        crate::lua::nodes::register_node_constructors(&lua).unwrap();
        crate::lua::signal::register(&lua, crate::lua::signal::DirtyFlag::new()).unwrap();
        lua.load("function box(extra) local n = { width = 10, height = 10 } for k, v in pairs(extra or {}) do n[k] = v end return rect(n) end").exec().unwrap();
        let panel =
            format!(r#"return panel {{ id = "p", layer = "top", child = textfield {{ width = 100, {field} }} }}"#);
        let surface = crate::lua::nodes::deserialize_lua_table(&lua.load(panel).eval().unwrap()).unwrap();
        let instances = [crate::layout::instance::SurfaceInstance {
            instance_id: "p".into(),
            declared_id: "p".into(),
            output: "TEST".into(),
            available: LogicalSize { width: 200.0, height: 200.0 },
            measured_axes: (false, false),
        }];
        Scene::new().apply(&[surface], &instances, &SHAPING, &lua).map(drop).map_err(|e| e.to_string())
    }

    const SECURE: &str = r#"secure_submit = { capability = "lock", action = "authenticate" }"#;

    fn slots(keys: &str) -> Result<(), String> {
        laid_out(&format!("{SECURE}, mask_slots = {{ {keys} }}"))
    }

    /// An allowlist, so this walks every property there is: what is not on it is refused, and nothing on
    /// it takes a handle, a callback or a value form nobody has checked. An image in `background` would
    /// be a new form here.
    #[test]
    fn a_slot_takes_only_kinds_and_properties_that_report_nothing() {
        const FORMS: &str = "Animations|Axes|BackgroundLayer[]|BorderColors|Bound|Color|Corners|Edges|Gradient|Length|Node[]|PathCommand[]|Ring|ShadowLayer[]|Shape|TextRun[]|boolean|integer|nil|number|number[]|string|table<string, number>";
        let lua = Lua::new();
        let admitted = |kind: &str, name: &str| {
            let node = lua.create_table().unwrap();
            node.raw_set("kind", kind).unwrap();
            node.raw_set(name, lua.create_table().unwrap()).unwrap();
            admit(&lua, &node, &mut 1).is_ok()
        };
        for kind in KINDS {
            assert_eq!(admitted(kind, "width"), SLOT_KINDS.contains(&kind), "{kind}");
        }
        let mut forms = std::collections::BTreeSet::new();
        for row in properties() {
            assert_eq!(admitted("rect", row.name), SLOT_PROPERTIES.contains(&row.name), "{}", row.name);
            if SLOT_PROPERTIES.contains(&row.name) {
                let ty = (row.ty)();
                // A bare `Bound` without choices takes the handle itself, as `geometry` and `settled` do.
                assert!(ty != "Bound" || !row.choices.is_empty(), "{}", row.name);
                forms.extend(ty.split('|').map(str::to_string));
            }
        }
        let forms = forms.into_iter().collect::<Vec<_>>().join("|");
        assert_eq!(forms, FORMS, "check the new form, then add it");
        // Every fill, `background`'s, a stroke's and a border's, ends as one of these: a new one stops here.
        let _: fn(Fill) = |fill| match fill {
            Fill::Color(_) | Fill::Gradient { .. } => {}
        };
    }

    #[test]
    fn an_unsafe_template_is_refused_at_any_depth() {
        let good = "max = 2, empty = function() return box() end, filled = function() return box() end";
        for (bad, says) in [
            ("animate = { effect = 100 }", "`mask_slots.filled.effect`"),
            // Its node would leave at full strength, whatever is typed.
            ("animate = { exit = { duration = 100, opacity = 0 } }", "`mask_slots.filled.exit`"),
            ("animate = state('a', {})", ".animate"),
            ("children = state('c', {})", ".children"),
            ("children = { nil, box() }", ".children[1]"),
            ("children = { row { children = { rect { id = 'deep' } } } }", ".children[1].children[1].id"),
            ("children = { image { source = '/x.png' } }", ".children[1]"),
        ] {
            let error = slots(&format!("{good}, filled = function() return box {{ {bad} }} end")).unwrap_err();
            assert!(error.contains(says) && error.contains("mask_slots"), "{bad}: {error}");
        }
        for (template, says) in [("empty", "mask_slots.empty.id"), ("cursor", "mask_slots.cursor.id")] {
            let error = slots(&format!("{good}, {template} = function() return box {{ id = 'x' }} end")).unwrap_err();
            assert!(error.contains(says), "{error}");
        }
        assert!(slots(&format!("{good}, layout = row {{ id = 'x' }}")).unwrap_err().contains("mask_slots.layout.id"));
        let nodes = |count| {
            slots(&format!(
                "{good}, filled = function()
                    local all = {{}}
                    for i = 2, {count} do all[#all + 1] = box() end
                    return box {{ children = all }}
                end"
            ))
        };
        assert_eq!(nodes(64), Ok(()));
        assert!(nodes(65).unwrap_err().contains("more than 64 nodes"));
    }

    /// The scene gets a raw copy, so what was checked is what stays: a table that answers `__index`
    /// differently later, or is written later, changes nothing.
    #[test]
    fn a_template_cannot_change_after_it_is_admitted() {
        let lua = Lua::new();
        let node: Table = lua
            .load(
                r#"local reads = 0
                animate = setmetatable({}, { __index = function(_, key)
                    reads = reads + 1
                    if reads > 1 then return { duration = 100, effect = { blur = 4 } } end
                end })
                child = { kind = "rect" }
                return { kind = "rect", animate = animate, children = { child } }"#,
            )
            .eval()
            .unwrap();
        let admitted = admit(&lua, &node, &mut 2).unwrap();
        lua.load("animate.effect = 100; child.on_click = function() end").exec().unwrap();
        lua.globals().set("node", admitted).unwrap();
        let reads = "local a, c = node.animate, node.children[1]; return a.exit == nil and a.effect == nil and c.on_click == nil";
        assert!(lua.load(reads).eval::<bool>().unwrap());
    }

    #[test]
    fn a_misdeclared_mask_slots_says_what_to_change() {
        let good = "max = 1, empty = function() return box() end, filled = function() return box() end";
        for (field, says) in [
            (format!("mask_slots = {{ {good} }}"), "secure_submit"),
            (format!("{SECURE}, mask_character = '*', mask_slots = {{ {good} }}"), "mask_character"),
            (format!("{SECURE}, placeholder = 'x', mask_slots = {{ {good} }}"), "placeholder"),
        ] {
            let error = laid_out(&field).unwrap_err();
            assert!(error.contains(says), "{error}");
        }
        for (bad, says) in [
            ("max = 0", "max"),
            ("max = 129", "max"),
            ("fade = 'slow'", "mask_slots.fade"),
            ("fade = { duration = 401, delay = 600 }", "1000 ms"),
            ("empty = 1", "mask_slots.empty"),
            ("filled = box()", "a function of the slot's index"),
            ("filled = function() end", "mask_slots.filled"),
            ("cursor = function() error('boom') end", "boom"),
            ("empty = function() return text { content = 'x' } end", "`rect`"),
            ("layout = row { children = {} }", "without `children`"),
        ] {
            let error = slots(&format!("{good}, {bad}")).unwrap_err();
            assert!(error.contains(says), "{bad}: {error}");
        }
        assert_eq!(slots(&format!("{good}, max = 128, fade = {{ duration = 400, delay = 600 }}")), Ok(()));
    }

    /// Changing `fade` once a slot has arrived starts nothing again.
    #[test]
    fn a_new_fade_leaves_finished_slots_alone() {
        let style = |ms| SlotStyle {
            max: 2,
            cursor: false,
            fade: Some(MoveSpec {
                duration: Duration::from_millis(ms),
                delay: Duration::ZERO,
                easing: Easing::default(),
            }),
        };
        let (mut levels, now) = (SlotLevels::default(), Instant::now());
        assert!(levels.step(1, &style(100), now));
        assert!(!levels.step(1, &style(100), now + Duration::from_millis(100)));
        assert!(!levels.step(1, &style(900), now + Duration::from_millis(200)), "the finished fade ran again");
    }

    /// The bytes go with the levels, not only the length, and no growth moves them first.
    #[test]
    fn a_wipe_overwrites_every_level() {
        let style = SlotStyle { max: 128, cursor: false, fade: None };
        let (mut levels, now) = (SlotLevels::default(), Instant::now());
        levels.step(3, &style, now);
        let at = levels.0.as_ptr();
        levels.step(128, &style, now);
        levels.wipe();
        assert!(levels.0.is_empty() && levels.0.as_ptr() == at);
        // SAFETY: `step` wrote 128 levels into this allocation and `wipe` overwrote them; none has a destructor.
        let bytes = unsafe { std::slice::from_raw_parts(at, 128) };
        assert!(
            bytes.iter().all(|level| !level.lit && level.shown == 0.0 && level.from == 0.0 && level.since > Some(now))
        );
    }
}
