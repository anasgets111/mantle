//! `json` global table (ADR-0057): the config's reader for structured subprocess output and its
//! writer for JSON arguments.
//!
//! `process.run`'s `on_line` fires once per newline-stripped line, so a config polling
//! `lsblk --json` accumulates and decodes the buffer. Without a decoder, such subprocesses are
//! fire-and-forget.

use mlua::{Lua, LuaSerdeExt, Table, Value};

/// The sole JSON-to-Lua mapping, used by pushed capability payloads and `json.decode`, so `null` maps
/// one way everywhere.
///
/// mlua's serde bridge defaults map `null` to truthy lightuserdata, so `if payload.field` would treat
/// null as data. Both `*_to_null` options are off: `null` becomes `nil` and erases the table key.
/// Cost: a JSON-array `null` leaves a hole and stops `ipairs` (`[1, null, 3]` yields one element, `#` is
/// 3). Null fields (tray `icon_path`, `toggle_state`) matter; no capability produces null elements.
pub fn to_lua(lua: &Lua, json: &serde_json::Value) -> mlua::Result<Value> {
    let options = mlua::serde::ser::Options::new().serialize_none_to_null(false).serialize_unit_to_null(false);
    lua.to_value_with(json, options)
}

/// The conversion error may be unreachable (`from_slice`'s recursion limit trips first) but
/// [`register`]'s contract promises the path.
fn decode(lua: &Lua, bytes: &[u8]) -> Result<Value, String> {
    let json: serde_json::Value = serde_json::from_slice(bytes).map_err(|err| err.to_string())?;
    to_lua(lua, &json).map_err(|err| format!("decoded, but could not be converted to a Lua value: {err}"))
}

/// The reverse of [`to_lua`]: a hole inside an array's length writes `null`, as a `null` element
/// decodes to a hole; `nil` alone writes `null`. A table whose keys are all positive integers is an
/// array, so `{}` writes `[]`, while at most half its slots are holes; any other key makes it an
/// object, whose keys must be strings.
///
/// mlua refuses functions, userdata and threads. [`Walk`] refuses what would pass silently or never
/// end: NaN and infinity, which serde_json writes as `null`, nesting past what decode reads, a
/// shared table expanding past [`MAX_VALUES`], a sparse array, and an array given a named key.
fn encode(lua: &Lua, value: Value) -> Result<String, String> {
    let options = mlua::serde::de::Options::new().encode_empty_tables_as_array(true);
    serde_json::to_string(&to_json(lua, value, options)?).map_err(|err| err.to_string())
}

/// The one conversion of a config's value to JSON, behind [`Walk`]: capability arguments, states,
/// `process.detach` options, `mantle call` answers and `json.encode`. `options` says whether `{}` is
/// an array; every other table converts alike.
pub fn to_json(lua: &Lua, value: Value, options: mlua::serde::de::Options) -> Result<serde_json::Value, String> {
    to_json_within(lua, value, options, usize::MAX)
}

/// [`to_json`], refusing before it copies any a value whose strings pass `max_bytes`: one string held
/// in a thousand slots is a thousand copies in JSON.
pub fn to_json_within(
    lua: &Lua,
    value: Value,
    options: mlua::serde::de::Options,
    max_bytes: usize,
) -> Result<serde_json::Value, String> {
    let array_mt = lua.array_metatable();
    Walk { lua, options, array_mt, path: Vec::new(), left: MAX_VALUES, max_bytes, bytes: 0 }.convert(value)
}

/// Why a value past `max_bytes` of JSON is refused.
pub fn over_limit(max_bytes: usize) -> String {
    format!("it is over the {max_bytes}-byte limit")
}

/// The deepest nesting `decode` reads back: serde_json's limit of 128 stops at the 128th container.
const MAX_DEPTH: usize = 127;

/// Values one encode may visit. A table shared n levels deep is walked 2^n times, and native code
/// runs no instruction hook, so this is the only stop.
/// ponytail: a 1Mi-value cap; raise it if a config legitimately encodes more.
const MAX_VALUES: usize = 1 << 20;

/// One [`to_json_within`]. Tables convert here, since mlua takes any table with a `#` for an array of
/// that length and drops the rest; it converts everything else.
struct Walk<'lua> {
    lua: &'lua Lua,
    options: mlua::serde::de::Options,
    array_mt: Table,
    /// The tables from the root to the current value, so a repeat is a cycle, not a shared table.
    path: Vec<*const std::ffi::c_void>,
    left: usize,
    max_bytes: usize,
    /// What the strings seen so far hold.
    bytes: usize,
}

impl Walk<'_> {
    fn convert(&mut self, value: Value) -> Result<serde_json::Value, String> {
        self.left = self.left.checked_sub(1).ok_or_else(|| format!("more than {MAX_VALUES} values"))?;
        let table = match value {
            Value::Table(table) => table,
            Value::Number(n) if !n.is_finite() => return Err(format!("{n} has no JSON form")),
            leaf => {
                if let Value::String(text) = &leaf {
                    self.bytes += text.as_bytes().len();
                    if self.bytes > self.max_bytes {
                        return Err(over_limit(self.max_bytes));
                    }
                }
                return self.lua.from_value_with(leaf, self.options).map_err(|err| err.to_string());
            }
        };
        let at = table.to_pointer();
        if self.path.contains(&at) {
            return Err("a table contains itself".into());
        }
        if self.path.len() == MAX_DEPTH {
            return Err(format!("tables nest deeper than {MAX_DEPTH}"));
        }
        self.path.push(at);
        let (mut items, mut highest, mut fields) = (Vec::new(), 0i64, serde_json::Map::new());
        for pair in table.pairs::<Value, Value>() {
            let (key, value) = pair.map_err(|err| err.to_string())?;
            let index = match key {
                Value::Integer(index) if index >= 1 => Some(index),
                // An integral float key past `i64`.
                Value::Number(n) if n >= 1.0 && n.fract() == 0.0 => Some(i64::MAX),
                _ => None,
            };
            let key = self.convert(key)?;
            let value = self.convert(value)?;
            match (index, key) {
                (Some(index), _) => {
                    highest = highest.max(index);
                    items.push((index, value));
                }
                (None, serde_json::Value::String(key)) => _ = fields.insert(key, value),
                (None, key) => return Err(format!("a table key must be a string or a positive integer, got {key}")),
            }
        }
        self.path.pop();
        let decoded = table.metatable().as_ref() == Some(&self.array_mt);
        if !fields.is_empty() {
            return match (decoded, items.is_empty()) {
                (true, _) => Err("a decoded array has a named key, which a JSON array cannot hold".into()),
                (_, false) => Err("a table has both list items and named keys, which JSON cannot hold".into()),
                _ => Ok(serde_json::Value::Object(fields)),
            };
        }
        if items.is_empty() && !decoded && !self.options.encode_empty_tables_as_array {
            return Ok(serde_json::Value::Object(fields));
        }
        // Before the array is allocated: `{ [2^40] = 1 }` would ask for that many nulls.
        // ponytail: refuses arrays over half holes; stream the serialization to accept any density.
        let count = items.len() as i64;
        if highest > 2 * count {
            return Err(format!("an array with {count} values up to index {highest} is more than half holes"));
        }
        let mut array = vec![serde_json::Value::Null; highest as usize];
        for (index, value) in items {
            array[index as usize - 1] = value;
        }
        Ok(serde_json::Value::Array(array))
    }
}

/// Registers `json.decode(text)` and `json.encode(value)`.
///
/// Decode returns one value, or `nil` plus a message, matching `io.open`. Failure is routine (`on_line`
/// supplies partial buffers and non-JSON stdout), so raising would force `pcall` everywhere. No trailing
/// `nil`: `table.insert(t, decoded, nil)` would take the table as a position and raise.
///
/// A bare top-level `null` succeeds as `nil`, indistinguishable from failure to `if t then`; a success
/// sentinel would bring back the truthy-lightuserdata bug [`to_lua`] avoids. Takes `mlua::LuaString` so
/// non-UTF-8 bytes reach serde as a decode error, not an argument-conversion raise.
pub fn register(lua: &Lua) -> mlua::Result<()> {
    super::luacats::lua_table!(lua, json)?;
    super::luacats::lua_fn!(
        lua,
        /// Decodes JSON and never raises: failure returns `nil, message`. JSON `null` also decodes to `nil`,
        /// and a `null` array element leaves a hole that stops `ipairs` (ADR-0057).
        /// [docs](https://anasgets111.github.io/mantle/guide/scripting.html#jsondecode)
        fn json.decode(lua, text: mlua::LuaString) -> (value: Value, error: Option<String>) as Result<Value, String> {
            super::signal::anchor_cpu_budget(lua);
            Ok(decode(lua, &text.as_bytes()))
        }
    )?;
    super::luacats::lua_fn!(
        lua,
        /// Encodes a value as compact JSON with sorted keys. A table with only positive integer keys is an
        /// array, so `{}` is `[]`, and a hole inside it is `null`; other tables need string keys. Raises
        /// on a function, userdata, cycle, NaN, infinity, nesting past 127, over 2^20 values, an array over
        /// half holes or a decoded array given a named key.
        /// [docs](https://anasgets111.github.io/mantle/guide/scripting.html#jsonencode)
        fn json.encode(
            lua,
            /// Tables, strings, numbers, booleans and `nil`.
            value: Value,
        ) -> String {
            super::signal::anchor_cpu_budget(lua);
            encode(lua, value).map_err(|err| mlua::Error::runtime(format!("json.encode: {err}")))
        }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lua::tests::lua_registered;

    fn encoded(lua: &Lua, chunk: &str) -> Result<String, String> {
        lua.load(chunk).eval::<String>().map_err(|err| err.to_string())
    }

    #[test]
    fn encode_writes_compact_sorted_json_that_decode_reads_back() {
        let lua = lua_registered(register);
        let text = encoded(&lua, r#"return json.encode({ b = { 1, 2.5, "x" }, a = true, c = { n = "é" } })"#);
        assert_eq!(text.as_deref(), Ok(r#"{"a":true,"b":[1,2.5,"x"],"c":{"n":"é"}}"#));
        let same: bool = lua
            .load(r#"local t = json.decode(json.encode({ 1, 2, { k = "v" } })) return t[2] == 2 and t[3].k == "v""#)
            .eval()
            .unwrap();
        assert!(same);
    }

    /// An action argument, a state or an answer loses nothing: what an array cannot hold raises.
    #[test]
    fn a_plain_conversion_keeps_every_key_or_refuses_the_table() {
        let lua = lua_registered(register);
        let json = |chunk: &str| to_json(&lua, lua.load(chunk).eval().unwrap(), Default::default());
        for mixed in ["{ 'a', mode = 'x' }", "{ list = { 'a', 'b', mode = 'x' } }", "{ [0] = 'z', 'a' }"] {
            assert!(json(mixed).is_err(), "{mixed}: {:?}", json(mixed));
        }
        for (chunk, expected) in [
            ("{ [1] = 'a', [3] = 'c' }", serde_json::json!(["a", null, "c"])),
            ("{ [1] = {}, [3] = { env = {} } }", serde_json::json!([{}, null, { "env": {} }])),
            ("{}", serde_json::json!({})),
            ("json.decode('[]')", serde_json::json!([])),
            ("{ b = { 1, 2.5, true }, a = 'x' }", serde_json::json!({ "a": "x", "b": [1, 2.5, true] })),
        ] {
            assert_eq!(json(chunk), Ok(expected), "{chunk}");
        }
    }

    /// A config polling an untrusted subprocess must get nil plus a message, never a raised error,
    /// a stack overflow, or a Lua argument error past its error check.
    #[test]
    fn decode_failure_returns_nil_and_a_message() {
        let lua = lua_registered(register);
        let deep = format!("{}1{}", "[".repeat(10_000), "]".repeat(10_000));
        for (input, case) in [
            (br#"{"volume":"#.to_vec(), "malformed input"),
            (deep.into_bytes(), "nesting deep enough to overflow a recursive walk"),
            (b"{\"name\":\"\xff\xfe\"}".to_vec(), "bytes that are not utf8"),
        ] {
            lua.globals().set("raw", lua.create_string(&input).unwrap()).unwrap();
            let (value, message): (Value, Option<String>) = lua.load("return json.decode(raw)").eval().unwrap();
            assert_eq!(value, Value::Nil, "{case}");
            assert!(
                message.is_some_and(|m| !m.is_empty()),
                "{case}: the second return has to carry something loggable"
            );
        }
    }

    /// Real captured `niri msg -j focused-window` input, preserving its non-ASCII title and
    /// `layout` null nested two levels deep.
    #[test]
    fn decode_reads_a_real_niri_focused_window_line_including_its_nested_nulls() {
        let lua = lua_registered(register);
        lua.globals()
            .set(
                "line",
                r#"{"id":2,"title":"◐ Docs/build-steps.md next step","app_id":"kitty","pid":1481,"workspace_id":11,"is_focused":true,"layout":{"pos_in_scrolling_layout":null,"tile_size":[1536.0,960.0],"window_size":[1536,960],"tile_pos_in_workspace_view":[192.0,120.0]},"focus_timestamp":{"secs":64419,"nanos":188252639}}"#,
            )
            .unwrap();
        let (title, scrolling_absent, width): (String, bool, i64) = lua
            .load(
                r#"
                local w = json.decode(line)
                return w.title, w.layout.pos_in_scrolling_layout == nil, w.layout.window_size[1]
                "#,
            )
            .eval()
            .unwrap();
        assert_eq!(title, "\u{25d0} Docs/build-steps.md next step", "non-ASCII text survives");
        assert!(scrolling_absent, "a null two levels down has to erase its key like a top-level one");
        assert_eq!(width, 1536, "an integer array element stays an integer, not a float");
    }
}
