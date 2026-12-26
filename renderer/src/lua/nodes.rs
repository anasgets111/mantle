//! Node constructors and `VirtualNode`, the loader's shallow table-to-Rust conversion.
//!
//! ponytail: shallow by design. `deserialize_lua_table` reads `kind`, refuses one with no
//! `properties::KINDS` row or a key no `properties` field declares, copies other keys unchanged,
//! never recurses into `children`/`child` (reconciliation's job), and does not validate shapes such
//! as `width` being an integer or `"fill"` (the layout engine is the only typed-property consumer).

use mlua::{Lua, Table, Value};

use crate::layout::node::PropMap;
use crate::lua::location::Site;

use crate::layout::node::properties;
#[cfg(test)]
mod stub_tests;
#[cfg(test)]
mod stubs;

use properties::{KINDS, accepted_properties, kind_bit, kind_of, row_in};
#[cfg(test)]
use properties::{accepted, refused};

/// The node kinds, one global constructor each.
pub(crate) fn node_kinds() -> impl Iterator<Item = &'static str> {
    KINDS.iter().copied()
}

/// Lua node table tagged with `kind`, carrying other properties unchanged. Not the final scene
/// node.
#[derive(Debug, Clone)]
pub struct VirtualNode {
    pub kind: &'static str,
    /// Shared: the kept child table, each instance and the resolve memo hold one copy.
    pub properties: std::rc::Rc<PropMap>,
    /// Where its constructor ran, for layout errors to name.
    pub site: Option<Site>,
}

/// The key a constructor records its [`Site`] under. Beside `kind` in the props table
/// rather than in a Rust map keyed by table: a table outlives no record of it, and a copied table
/// passed to a constructor again gets that call's line.
pub(crate) const SITE: &str = "__site";

/// The line that built `table`, if it was built by a constructor.
pub(crate) fn site_of(table: &Table) -> Option<Site> {
    table.raw_get::<Value>(SITE).ok().as_ref().and_then(Site::from_lua)
}

#[derive(Debug, thiserror::Error)]
pub enum DeserializeError {
    #[error(transparent)]
    Lua(#[from] mlua::Error),
    #[error("node table has no `kind` field")]
    MissingKind,
    #[error("node table's `kind` field is not a string")]
    KindNotAString,
    /// A key no parser for this `kind` reads; rejected instead of copied through
    /// (`properties::properties`).
    #[error("no property `{property}`; {hint}")]
    UnknownProperty { kind: String, property: String, hint: String },
    /// A kind with no `properties::KINDS` row, and so no vocabulary to key a map by (ADR-0219).
    #[error("`{0}` is not a node kind")]
    UnsupportedKind(String),
}

/// A removed kind and its replacement. Its constructor stays only to raise this, so a stale config
/// fails at the call naming the fix instead of at "attempt to call a nil value" (ADR-0295).
pub(crate) const REMOVED_KIND: (&str, &str) = ("button", "put on_click on a rect, row or column");

/// Registers each [`node_kinds`] entry as a constructor that tags its props table with `kind`.
pub fn register_node_constructors(lua: &Lua) -> mlua::Result<()> {
    for kind in node_kinds() {
        lua.globals().set(
            kind,
            lua.create_function(move |lua, props: Table| {
                props.set("kind", kind)?;
                props.set(SITE, Site::to_lua(Site::of_caller(lua)))?;
                Ok(props)
            })?,
        )?;
    }
    let (removed, fix) = REMOVED_KIND;
    lua.globals().set(
        removed,
        lua.create_function(move |lua, _: mlua::MultiValue| -> mlua::Result<()> {
            Err(mlua::Error::runtime(Site::lead(Site::of_caller(lua), format!("{removed} was removed: {fix}"))))
        })?,
    )
}

/// Converts one Lua node table into a [`VirtualNode`]: pulls out `kind`, copies every other
/// key-value pair into `properties` as-is. Does not recurse into `children`/`child`.
pub fn deserialize_lua_table(table: &Table) -> Result<VirtualNode, DeserializeError> {
    let (kind, bit) = match table.get::<Value>("kind")? {
        // Borrowed for the lookup: the static the row hands back is what the node keeps, so a
        // supported kind allocates nothing. Only a refusal copies the spelling (ADR-0219).
        Value::String(s) => match s.to_str().ok().and_then(|text| kind_bit(&text)).map(|bit| (kind_of(bit), bit)) {
            Some(entry) => entry,
            None => return Err(DeserializeError::UnsupportedKind(s.to_string_lossy())),
        },
        Value::Nil => return Err(DeserializeError::MissingKind),
        _ => return Err(DeserializeError::KindNotAString),
    };

    let mut properties = PropMap::default();
    let mut site = None;
    for pair in table.pairs::<Value, Value>() {
        let (key, value) = pair?;
        let name = match &key {
            Value::String(s) => match s.to_str() {
                Ok(text) if &*text == "kind" => continue,
                Ok(text) if &*text == SITE => {
                    site = Site::from_lua(&value);
                    continue;
                }
                Ok(text) => row_in(bit, &text).map(|row| row.name),
                Err(_) => None,
            },
            _ => None,
        };
        let Some(name) = name else {
            // Lossy: `Value::to_string` refuses the key this arm exists to name.
            let property = match &key {
                Value::String(s) => s.to_string_lossy(),
                other => other.to_string()?,
            };
            let accepted = accepted_properties(kind);
            let hint = super::hint::hint(&property, &accepted);
            return Err(DeserializeError::UnknownProperty { kind: kind.to_string(), property, hint });
        };
        properties.insert(name, value);
    }

    Ok(VirtualNode { kind, properties: properties.into(), site })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lua_with_constructors() -> Lua {
        crate::lua::tests::lua_registered(register_node_constructors)
    }

    /// Per-kind check: `layer` is root-role topology, not a `rect` property, and a root has no
    /// parent to be placed in, so no `align_h`/`align_v` and, but for a `panel`'s offset, no `margin`.
    #[test]
    fn a_property_of_another_kind_is_refused_too() {
        let lua = lua_with_constructors();
        for (source, property) in [
            (r#"return rect { layer = "top" }"#, "layer"),
            ("return window { margin = 4 }", "margin"),
            ("return popup { margin = 4 }", "margin"),
            ("return lock { margin = 4 }", "margin"),
            (r#"return panel { align_h = "end" }"#, "align_h"),
            (r#"return lock { align_v = "end" }"#, "align_v"),
            // Removed for `shadows`; a stale config must fail, not silently lose its shadow.
            // ADR-0260: only a box has a box to cast, so text's shadow is always its content's.
            (r#"return text { shadow_mode = "box" }"#, "shadow_mode"),
            ("return rect { shadow_blur = 8 }", "shadow_blur"),
            ("return rect { content_blur = 2 }", "content_blur"),
            ("return rect { backdrop_blur = 2 }", "backdrop_blur"),
        ] {
            let table: mlua::Table = lua.load(source).eval().unwrap();
            let err = deserialize_lua_table(&table).unwrap_err();
            assert!(
                matches!(&err, DeserializeError::UnknownProperty { property: name, .. } if name == property),
                "{source}: {err}"
            );
        }
        for (source, why) in [
            ("return panel { margin = 4 }", "a panel's `margin` offsets it from its anchored edges"),
            (r#"return rect { shadow_mode = "content" }"#, "a box takes `shadow_mode`"),
        ] {
            let table: mlua::Table = lua.load(source).eval().unwrap();
            assert!(deserialize_lua_table(&table).is_ok(), "{why}");
        }
    }

    /// A near miss names the one property; the full list only helps when nothing is close.
    #[test]
    fn an_unknown_property_names_the_close_match_or_else_every_accepted_name() {
        let lua = lua_with_constructors();
        let unknown = |source: &str| deserialize_lua_table(&lua.load(source).eval().unwrap()).unwrap_err().to_string();

        assert_eq!(unknown(r#"return text { contnet = "x" }"#), "no property `contnet`; did you mean `content`?");
        let far = unknown(r#"return text { zzz = 1 }"#);
        assert!(far.starts_with("no property `zzz`; expected one of `"), "{far}");
        assert!(far.contains("content"), "{far}");
    }
}
