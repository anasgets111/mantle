//! Rust-Lua marshalling boundary, enforcing strict, non-coercive rules for `f64`, `i64`/`u64`,
//! and `String`. `mlua` maps shape but does not reject NaN, unsafe integers, or oversized
//! strings.

use crate::geometry::{LogicalPoint, LogicalRect};
use mlua::Value;

/// `2^53 - 1`, the largest exact integer in Lua's IEEE-754-double `number`, even when its integer
/// subtype holds it.
const MAX_SAFE_INTEGER: i64 = (1i64 << 53) - 1;
const MIN_SAFE_INTEGER: i64 = -MAX_SAFE_INTEGER;

pub(crate) const MAX_STRING_BYTES: usize = 64 * 1024;

/// `path` with a leading `~/` expanded under `$HOME`, or a Lua error naming `what` but not the
/// path, an action argument that can hold a secret (#129).
pub(crate) fn expand_path(what: &str, path: &str) -> mlua::Result<String> {
    shared::expand_tilde(path)
        .map(std::borrow::Cow::into_owned)
        .map_err(|err| mlua::Error::runtime(format!("{what}: {err}")))
}

/// `path` absolute or `~/` under `$HOME`, or a Lua error naming `what`: a relative one would resolve
/// against the working directory, which nothing sets.
pub(crate) fn absolute_path(what: &str, path: &str) -> mlua::Result<std::path::PathBuf> {
    shared::expand_home(path).map_err(|err| mlua::Error::runtime(format!("{what}: {err}, got {}", preview_str(path))))
}

/// The one wording for a value outside its closed range; `got` is spelled by [`number_word`] or `preview_for_error`.
pub(crate) fn out_of_range(
    low: impl std::fmt::Display,
    high: impl std::fmt::Display,
    got: impl std::fmt::Display,
) -> String {
    format!("must be within [{low}, {high}], got {got}")
}

/// A Rust float as Lua prints it, led by its type: `number 2.5`, `number 1.0`, `number nan`.
pub(crate) fn number_word(n: impl std::fmt::Debug) -> String {
    format!("number {n:?}").replace("NaN", "nan")
}

/// A Lua number argument and the value as written, so a range error says `integer 0` for `0` and
/// `number 0.0` for `0.0`. Unlike `f64`, refuses a numeric string.
pub(crate) struct Num(pub f64, pub mlua::Value);

impl mlua::FromLua for Num {
    fn from_lua(value: mlua::Value, _: &mlua::Lua) -> mlua::Result<Self> {
        match value {
            mlua::Value::Integer(i) => Ok(Self(i as f64, value)),
            mlua::Value::Number(n) => Ok(Self(n, value)),
            other => {
                Err(mlua::Error::FromLuaConversionError { from: other.type_name(), to: "f64".into(), message: None })
            }
        }
    }
}

/// A rect as the `{ x, y, width, height }` table Lua reads: `on_click`'s argument, `hover_rect` and
/// `geometry` (ADR-0050 decision 3).
pub(crate) fn rect_table(lua: &mlua::Lua, rect: LogicalRect) -> mlua::Result<mlua::Table> {
    let table = lua.create_table()?;
    table.set("x", rect.x)?;
    table.set("y", rect.y)?;
    table.set("width", rect.width)?;
    table.set("height", rect.height)?;
    Ok(table)
}

/// The node-local `{ x, y }` table `on_drag`, `on_click` and `on_drop` pass.
pub(crate) fn local_pointer_table(lua: &mlua::Lua, local: LogicalPoint) -> mlua::Result<mlua::Table> {
    let pointer = lua.create_table()?;
    pointer.set("x", local.x)?;
    pointer.set("y", local.y)?;
    Ok(pointer)
}

/// Held `(ctrl, shift, alt, super)` as the `Modifiers` table `on_key` and the pointer handlers read.
pub(crate) fn modifiers_table(lua: &mlua::Lua, held: [bool; 4]) -> mlua::Result<mlua::Table> {
    let table = lua.create_table()?;
    for (name, held) in ["ctrl", "shift", "alt", "super"].into_iter().zip(held) {
        table.set(name, held)?;
    }
    Ok(table)
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum MarshalError {
    #[error("number must be finite, got NaN or Inf")]
    NotFinite,
    #[error("integer outside [{MIN_SAFE_INTEGER}, {MAX_SAFE_INTEGER}]")]
    IntegerOutOfRange,
    #[error("string is {len} bytes, over the {MAX_STRING_BYTES}-byte cap")]
    StringTooLong { len: usize },
}

pub fn check_number(value: f64) -> Result<f64, MarshalError> {
    if value.is_finite() { Ok(value) } else { Err(MarshalError::NotFinite) }
}

pub fn check_integer(value: i64) -> Result<i64, MarshalError> {
    if (MIN_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&value) {
        Ok(value)
    } else {
        Err(MarshalError::IntegerOutOfRange)
    }
}

pub fn check_string_len(len: usize) -> Result<(), MarshalError> {
    if len <= MAX_STRING_BYTES { Ok(()) } else { Err(MarshalError::StringTooLong { len }) }
}

/// Refuses a key of a config sub-table (`padding`, `anchor`, a `session_process` spec, ...) that
/// is not in `keys`: nothing would read it, so a typo there did nothing, silently. The error names
/// the lowest-sorting unknown key, so two typos always report the same one; the caller adds whose
/// table it is.
pub(crate) fn only_keys(table: &mlua::Table, keys: &[&str]) -> Result<(), String> {
    let mut unknown: Vec<String> = Vec::new();
    for pair in table.pairs::<mlua::Value, mlua::Value>() {
        match pair.map_err(|e| e.to_string())?.0 {
            mlua::Value::String(key) if keys.iter().any(|known| key.as_bytes() == known.as_bytes()) => {}
            mlua::Value::String(key) => unknown.push(format!("`{}`", key.to_string_lossy())),
            mlua::Value::Integer(key) => unknown.push(format!("`{key}`")),
            mlua::Value::Number(key) => unknown.push(format!("`{key}`")),
            other => unknown.push(format!("of type {}", other.type_name())),
        }
    }
    let Some(first) = unknown.into_iter().min() else { return Ok(()) };
    Err(format!("unknown key {first}; {}", super::hint::hint(first.trim_matches('`'), keys)))
}

/// "got {shown}; did you mean `c`?" or "got {shown}; expected one of `a`, `b`".
pub(crate) fn expected_one_of(names: &[&str], got: &str, shown: &str) -> String {
    format!("got {shown}; {}", super::hint::hint(got, names))
}

/// What `names` gives the string `value` of option `key`, `default` for `nil`.
pub(crate) fn named<T, const N: usize>(
    key: &str,
    value: &mlua::Value,
    names: [(&str, T); N],
    default: T,
) -> Result<T, String> {
    let name = match value {
        mlua::Value::Nil => return Ok(default),
        mlua::Value::String(name) => name,
        other => return Err(format!("`{key}` must be a string, got {}", preview_for_error(other))),
    };
    let known = names.each_ref().map(|(known, _)| *known);
    names.into_iter().find(|(known, _)| name.as_bytes() == known.as_bytes()).map(|(_, v)| v).ok_or_else(|| {
        let hint = expected_one_of(&known, &name.to_string_lossy(), &preview_for_error(value));
        format!("`{key}` is not a {key}, {hint}")
    })
}

/// A config list's entries `1..=n` in order, ending at the first hole, which reads as `nil` so
/// the caller's per-entry check names its index. `ipairs` and `sequence_values` stop at a hole and
/// `#` may count past it, so either silently drops or pads entries; walking every key catches
/// `{ a, nil, c }`. Refuses a named key, which no reader of a list sees. ponytail: a trailing `nil`
/// leaves no key behind and stays undetectable.
pub(crate) fn list_entries(table: &mlua::Table) -> Result<Vec<mlua::Value>, String> {
    let mut entries: Vec<(i64, mlua::Value)> = Vec::new();
    for pair in table.pairs::<mlua::Value, mlua::Value>() {
        match pair.map_err(|e| e.to_string())? {
            (mlua::Value::Integer(index), value) if index >= 1 => entries.push((index, value)),
            (mlua::Value::String(key), _) => {
                return Err(format!("key `{}` is not a list index", key.to_string_lossy()));
            }
            (mlua::Value::Integer(index), _) => return Err(format!("key {index} is not a list index")),
            (mlua::Value::Number(index), _) => return Err(format!("key {index} is not a list index")),
            (other, _) => return Err(format!("{} key is not a list index", a_type(&other))),
        }
    }
    entries.sort_unstable_by_key(|(index, _)| *index);
    let mut list = Vec::with_capacity(entries.len());
    for (position, (index, value)) in (1..).zip(entries) {
        if index != position {
            list.push(mlua::Value::Nil);
            break;
        }
        list.push(value);
    }
    Ok(list)
}

/// `value`'s type with its article: "nil", "an integer", "a string".
pub(crate) fn a_type(value: &mlua::Value) -> String {
    match value.type_name() {
        "nil" => "nil".into(),
        name @ ("integer" | "error") => format!("an {name}"),
        name => format!("a {name}"),
    }
}

/// Maximum rejected-value preview, separate from [`MAX_STRING_BYTES`]: 200 bytes bounds a
/// `rescue` `error_log` line without limiting valid string properties.
const MAX_ERROR_VALUE_PREVIEW_BYTES: usize = 200;

/// Formats a rejected Lua value for an error message without first formatting an oversized
/// string in full:
/// `rect { radius = string.rep("x", 20 * 1024 * 1024) }` would otherwise allocate and escape 20 MB
/// on the Wayland dispatch thread. [`check_string_len`]'s 64KB cap does not apply because the
/// wrong-type path never reaches `layout::node::checked_string`.
pub(crate) fn preview_for_error(value: &Value) -> String {
    match value {
        Value::Nil => "nil".into(),
        Value::Boolean(b) => format!("boolean {b}"),
        Value::Integer(i) => format!("integer {i}"),
        Value::Number(n) => number_word(n),
        // Borrow the Lua buffer and measure before formatting: this is O(1) and copies nothing.
        Value::String(s) if s.as_bytes().len() <= MAX_ERROR_VALUE_PREVIEW_BYTES => format!("string {s:?}"),
        Value::String(s) => oversized(&s.as_bytes()),
        other => other.type_name().into(),
    }
}

/// [`preview_for_error`] for a string Rust already holds.
pub(crate) fn preview_str(s: &str) -> String {
    if s.len() <= MAX_ERROR_VALUE_PREVIEW_BYTES { format!("string {s:?}") } else { oversized(s.as_bytes()) }
}

/// Slice before formatting, so a 20 MB string costs O(200 bytes), not O(len). Lossy rendering is
/// intentional: this is a log preview, and the byte boundary may split a codepoint.
fn oversized(bytes: &[u8]) -> String {
    let prefix = String::from_utf8_lossy(&bytes[..MAX_ERROR_VALUE_PREVIEW_BYTES]);
    let total_len = bytes.len();
    format!(
        "string {prefix:?}... -- {total_len} bytes total, truncated to the first {MAX_ERROR_VALUE_PREVIEW_BYTES} here"
    )
}
