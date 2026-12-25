//! A node property's value type: the parser the engine reads it with and, through [`LuaType`], the
//! type `lua-meta` declares for it. `layout::node::properties` declares every property as a
//! [`Field`] of one, so the stub cannot name a type the parser does not read. The value types
//! particular to one property live beside the code that uses them; the shared ones are here.

use std::marker::PhantomData;
use std::sync::Arc;

use mlua::{Function, Value};

use super::{
    LayoutError, PropMap, Rgba, checked_string, expected, input, invalid, lua_hex_color, parse_hex_color,
    preview_for_error, preview_str, reject_signal_in_structural_field, value_as_f32,
};
use crate::layout::node::properties::{Absent, Property, kind_of};
use crate::lua::luacats::{LuaType, spelled};
use crate::lua::marshal::{number_word, out_of_range};
use crate::lua::signal::{self, is_signal};

pub(crate) trait Prop: LuaType {
    type Out;
    /// A closed set's names, which the stubs spell as a union or an alias ahead of [`LuaType::lua`].
    const CHOICES: &'static [&'static str] = &[];
    /// Copied past `resolve_declared` as written, signal and all: [`Structural`] and [`Handle`].
    const RAW: bool = false;
    /// Declared only to refuse, so it accepts no value and nothing animates it: [`Refused`].
    const REFUSED: bool = false;
    /// `value` is the property's entry, `None` when absent; `row` carries its name, range and default.
    fn read(row: &Property, value: Option<&Value>) -> Result<Self::Out, LayoutError>;
    /// What a [`Bound`] signal reads as in `surface_specs`, which may call no getter (ADR-0049's second amendment).
    fn deferred(row: &Property) -> Result<Self::Out, LayoutError> {
        Self::read(row, None)
    }
}

/// One declared property: its row and, in the type, how it parses.
pub(crate) struct Field<T> {
    pub row: Property,
    of: PhantomData<fn() -> T>,
}

impl<T: Prop> Field<T> {
    pub(crate) const fn new(row: Property) -> Self {
        Self { row, of: PhantomData }
    }

    pub(crate) fn read(&self, properties: &PropMap) -> Result<T::Out, LayoutError> {
        T::read(&self.row, properties.get(self.row.name))
    }
}

impl<T: Prop<Out = String>> Field<T> {
    /// A [`Name`] whose default spells the surface's `id` as `{id}`: only the default (also the
    /// placeholder for a signal) is formatted; a written string is taken as written.
    pub(crate) fn read_with_id(&self, properties: &PropMap, id: &str) -> Result<String, LayoutError> {
        let name = self.read(properties)?;
        Ok(match properties.get(self.row.name) {
            Some(Value::String(_)) => name,
            _ => name.replace("{id}", id),
        })
    }
}

/// `T`, or a signal of one, resolved at most once per pass (ADR-0044) and kept until it is written
/// (ADR-0270). The stubs spell it `T|Bound`.
pub(crate) struct Bound<T>(PhantomData<T>);

impl<T: LuaType> LuaType for Bound<T> {
    fn lua() -> String {
        match T::lua() {
            inner if inner.is_empty() => "Bound".to_string(),
            inner => format!("{inner}|Bound"),
        }
    }
}

impl<T: Prop> Prop for Bound<T> {
    type Out = T::Out;
    const CHOICES: &'static [&'static str] = T::CHOICES;
    fn read(row: &Property, value: Option<&Value>) -> Result<T::Out, LayoutError> {
        match value {
            Some(Value::UserData(ud)) if is_signal(ud) => T::deferred(row),
            value => T::read(row, value),
        }
    }
}

/// `T`, never a signal: read once per evaluation to make a structural decision (a surface's
/// placement, a node's identity), which a value changing between passes would leave stale.
pub(crate) struct Structural<T>(PhantomData<T>);

impl<T: LuaType> LuaType for Structural<T> {
    fn lua() -> String {
        T::lua()
    }
}

impl<T: Prop> Prop for Structural<T> {
    type Out = T::Out;
    const CHOICES: &'static [&'static str] = T::CHOICES;
    const RAW: bool = true;
    fn read(row: &Property, value: Option<&Value>) -> Result<T::Out, LayoutError> {
        if let Some(value) = value {
            reject_signal_in_structural_field(row.name, value)?;
        }
        T::read(row, value)
    }
}

/// The signal handle itself, which the engine writes (`hover`, `focused`, `geometry`, `elided`, `settled`) or reads and clamps
/// (`scroll`); any other value is inert, since the handles refuse every kind they must not write.
pub(crate) struct Handle;

spelled!(Handle => "Bound");

impl Prop for Handle {
    type Out = Option<signal::Signal>;
    const RAW: bool = true;
    fn read(_: &Property, value: Option<&Value>) -> Result<Self::Out, LayoutError> {
        Ok(match value {
            Some(Value::UserData(ud)) => signal::from_userdata(ud),
            _ => None,
        })
    }
}

/// `reset_on_close`'s list of `state` and `scroll` handles (ADR-0289); raw, since the engine writes
/// the handles rather than reading their values.
pub(crate) struct Resets;

spelled!(Resets => "(StateSignal<any>|ScrollSignal)[]");

impl Prop for Resets {
    type Out = Vec<signal::Signal>;
    const RAW: bool = true;
    fn read(row: &Property, value: Option<&Value>) -> Result<Self::Out, LayoutError> {
        let expected = "expected a list of state(...) and scroll(...) handles";
        let Some(value) = value else { return Ok(Vec::new()) };
        let Value::Table(table) = value else {
            return Err(invalid(row.name, format!("{expected}, got {}", preview_for_error(value))));
        };
        let entries =
            crate::lua::marshal::list_entries(table).map_err(|why| invalid(row.name, format!("{expected}: {why}")))?;
        (1..)
            .zip(&entries)
            .map(|(index, entry)| {
                signal::reset_target(entry)
                    .map_err(|got| invalid(row.name, format!("entry {index} is {got}; {expected}")))
            })
            .collect()
    }
}

/// A named plain-field target. It stays raw so the handle can be matched after a click's pass.
pub(crate) struct Focus;

spelled!(Focus => "FocusHandle");

impl Prop for Focus {
    type Out = Option<String>;
    const RAW: bool = true;
    fn read(row: &Property, value: Option<&Value>) -> Result<Self::Out, LayoutError> {
        let Some(value) = value else { return Ok(None) };
        crate::lua::focus::name(value).map(Some).ok_or_else(|| {
            invalid(row.name, format!("expected a focus_target(name) handle, got {}", preview_for_error(value)))
        })
    }
}

/// A number, the row's default when absent and within its range when it has one.
pub(crate) struct Num;

spelled!(Num => f32::lua());

impl Prop for Num {
    type Out = f32;
    fn read(row: &Property, value: Option<&Value>) -> Result<f32, LayoutError> {
        let Some(value) = value else {
            let Absent::Number(n) = row.absent else { return Err(invalid(row.name, "has no default number")) };
            return Ok(n);
        };
        let n = value_as_f32(row.name, value)?
            .ok_or_else(|| invalid(row.name, format!("expected a number, got {}", preview_for_error(value))))?;
        within_value(row, n, value)
    }
}

/// An optional pixel bound: `max_width`/`max_height` cap a `Content`-sized node's growth, leaving
/// the overflow for `scroll`; `min_width`/`min_height` floor it. Percent and `"fill"` bounds add no
/// meaning beyond a fixed size.
pub(crate) struct Pixels;

spelled!(Pixels => f32::lua());

impl Prop for Pixels {
    type Out = Option<f32>;
    fn read(row: &Property, value: Option<&Value>) -> Result<Option<f32>, LayoutError> {
        let Some(value) = value else { return Ok(None) };
        match value_as_f32(row.name, value)? {
            Some(n) => within_value(row, n, value).map(Some),
            None => Err(invalid(row.name, format!("expected a number of pixels, got {}", preview_for_error(value)))),
        }
    }
}

/// Positive integer track span (`column_span`, `row_span`), defaulting to `1` within `row.range`.
pub(crate) struct Span;

spelled!(Span => i64::lua());

impl Prop for Span {
    type Out = u16;
    fn read(row: &Property, value: Option<&Value>) -> Result<u16, LayoutError> {
        let Some(value) = value else {
            return Ok(1);
        };
        let n = match value {
            Value::Integer(i) => *i as f64,
            Value::Number(n) if n.is_finite() && n.fract() == 0.0 => *n,
            other => {
                return Err(invalid(row.name, format!("expected an integer, got {}", preview_for_error(other))));
            }
        };
        let (low, high) = row.range.unwrap_or((1.0, f32::from(u16::MAX)));
        if n < f64::from(low) || n > f64::from(high) {
            return Err(invalid(row.name, out_of_range(low, high, preview_for_error(value))));
        }
        Ok(n as u16)
    }
}

/// `n` inside `row`'s closed range, if it has one.
pub(crate) fn within(row: &Property, n: f32) -> Result<f32, LayoutError> {
    row.range.map_or(Ok(n), |range| within_range(row.name, range, n))
}

/// `n` inside the closed range `(low, high)` of the property or field `name`.
pub(crate) fn within_range(name: &str, (low, high): (f32, f32), n: f32) -> Result<f32, LayoutError> {
    if (low..=high).contains(&n) { Ok(n) } else { Err(invalid(name, out_of_range(low, high, number_word(n)))) }
}

/// [`within`] for a number read from `value`, so the error says `integer 2`, not `number 2.0`.
pub(crate) fn within_value(row: &Property, n: f32, value: &Value) -> Result<f32, LayoutError> {
    within(row, n).map_err(|_| {
        let (low, high) = row.range.unwrap_or_default();
        invalid(row.name, out_of_range(low, high, preview_for_error(value)))
    })
}

/// A boolean, the row's default when absent.
pub(crate) struct Flag;

spelled!(Flag => bool::lua());

impl Prop for Flag {
    type Out = bool;
    fn read(row: &Property, value: Option<&Value>) -> Result<bool, LayoutError> {
        match value {
            None => match row.absent {
                Absent::Bool(b) => Ok(b),
                _ => Err(invalid(row.name, "has no default boolean")),
            },
            Some(Value::Boolean(b)) => Ok(*b),
            Some(other) => Err(invalid(row.name, format!("expected a boolean, got {}", preview_for_error(other)))),
        }
    }
}

/// The row's `Absent::Lua` string literal without its quotes, `""` when it has none.
fn literal(row: &Property) -> &'static str {
    match row.absent {
        Absent::Lua(literal) => literal.trim_matches('"'),
        _ => "",
    }
}

/// A string under the 64 KiB cap; absent, the row's literal default. An absent `content` or
/// `source` is empty for the pre-first-push nil rule (ADR-0044): a capability signal reads `nil`
/// until its first snapshot.
pub(crate) struct Text;

spelled!(Text => String::lua());

impl Prop for Text {
    type Out = String;
    fn read(row: &Property, value: Option<&Value>) -> Result<String, LayoutError> {
        match value {
            None => Ok(literal(row).to_string()),
            Some(Value::String(s)) => checked_string(row.name, s),
            Some(other) => Err(invalid(row.name, format!("expected a string, got {}", preview_for_error(other)))),
        }
    }
}

/// `path` with a leading `~/` expanded under `$HOME`, so caches and decoders only see absolute paths.
pub(crate) fn expand_tilde(property: &str, path: &str) -> Result<String, LayoutError> {
    shared::expand_tilde(path).map(std::borrow::Cow::into_owned).map_err(|err| invalid(property, err.to_string()))
}

/// [`Text`] that names a file, or for an icon a theme name: a leading `~/` is expanded under `$HOME`.
pub(crate) struct FileText;

spelled!(FileText => String::lua());

impl Prop for FileText {
    type Out = String;
    fn read(row: &Property, value: Option<&Value>) -> Result<String, LayoutError> {
        expand_tilde(row.name, &Text::read(row, value)?)
    }
}

/// `icon.name`: one [`FileText`], or a list of them tried in order, which ends in `""` to tell a list
/// of one from a lone name. Shared, as every paint clones it.
pub(crate) struct IconNames;

spelled!(IconNames => format!("{0}|({0}|Bound)[]", String::lua()));

impl Prop for IconNames {
    type Out = Arc<[String]>;
    fn read(row: &Property, value: Option<&Value>) -> Result<Arc<[String]>, LayoutError> {
        match value {
            Some(value) => icon_names(row.name, value),
            None => Ok(Arc::new([literal(row).to_string()])),
        }
    }
}

/// [`IconNames`] from a value, for `palette.quantize`'s `icon` too.
pub(crate) fn icon_names(property: &str, value: &Value) -> Result<Arc<[String]>, LayoutError> {
    match value {
        Value::Table(_) => input::read::<Vec<String>>(property, property, value.clone())?
            .iter()
            .map(|name| expand_tilde(property, name))
            .chain([Ok(String::new())])
            .collect(),
        Value::String(name) => Ok(Arc::new([expand_tilde(property, &checked_string(property, name)?)?])),
        other => Err(expected(property, "a string or a list of strings", other)),
    }
}

/// [`FileText`] that is an absolute path or empty (ADR-0253): a relative one would resolve against
/// whatever directory the Renderer started in.
pub(crate) struct Path;

spelled!(Path => String::lua());

impl Prop for Path {
    type Out = String;
    fn read(row: &Property, value: Option<&Value>) -> Result<String, LayoutError> {
        let path = FileText::read(row, value)?;
        if !path.is_empty() && !path.starts_with('/') {
            return Err(invalid(row.name, format!("expected an absolute path, got {}", preview_str(&path))));
        }
        Ok(path)
    }
}

/// A surface's string field: `id`, `output`, `namespace`, `parent`, `title`, `app_id`. Absent, the
/// row's literal default, where `{id}` stands for the surface's `id`, or an error when it is
/// required. Several reach Wayland requests, whose generated code panics on a NUL and whose
/// messages stop at 4096 bytes, so either is refused; a live `title` that breaks one reads its
/// default, as any refused signal value does.
pub(crate) struct Name;

/// Under Wayland's 4096-byte message, even after `to_string_lossy` triples invalid UTF-8.
pub(crate) const MAX_NAME_BYTES: usize = 1024;

spelled!(Name => String::lua());

impl Prop for Name {
    type Out = String;
    fn read(row: &Property, value: Option<&Value>) -> Result<String, LayoutError> {
        match value {
            None if row.absent == Absent::Required => {
                Err(invalid(row.name, format!("surface node requires `{}`", row.name)))
            }
            None => Ok(literal(row).to_string()),
            Some(Value::String(s)) => match s.as_bytes().len() {
                _ if s.as_bytes().contains(&0) => Err(invalid(row.name, "must not contain a NUL byte")),
                len if len > MAX_NAME_BYTES => {
                    Err(invalid(row.name, format!("is {len} bytes, past the {MAX_NAME_BYTES}-byte cap")))
                }
                _ => Ok(s.to_string_lossy()),
            },
            Some(other) => Err(invalid(row.name, format!("expected a string, got {}", preview_for_error(other)))),
        }
    }
}

/// The optional `id` on every node kind, one level below a surface's root (ADR-0045 decisions 1-2).
/// `None` means no id: `pair_children_by_id_then_position` pairs an id-less child positionally
/// against its id-less siblings. Non-UTF-8 is refused rather than converted: `to_string_lossy` maps
/// `"\xFF"` and `"\xFE"` both to `U+FFFD`, so distinct ids would compare equal and a fresh child
/// could claim the wrong counterpart. Scoping and duplicates are the pairing's to check.
pub(crate) struct Id;

spelled!(Id => String::lua());

impl Prop for Id {
    type Out = Option<String>;
    fn read(row: &Property, value: Option<&Value>) -> Result<Option<String>, LayoutError> {
        match value {
            None => Ok(None),
            Some(Value::String(s)) => s.to_str().map(|s| Some((*s).to_owned())).map_err(|_| {
                invalid(
                    row.name,
                    "must be valid UTF-8 -- an id is compared for equality, so it cannot be converted lossily",
                )
            }),
            Some(other) => Err(invalid(row.name, format!("expected a string, got {}", preview_for_error(other)))),
        }
    }
}

/// `"#RRGGBB"` or `"#RRGGBBAA"`; absent, the row's literal default or `None`.
pub(crate) struct Color;

spelled!(Color => "Color");

impl Prop for Color {
    type Out = Option<Rgba>;
    fn read(row: &Property, value: Option<&Value>) -> Result<Option<Rgba>, LayoutError> {
        let Some(value) = value else {
            return match literal(row) {
                "" => Ok(None),
                hex => parse_hex_color(row.name, hex).map(Some),
            };
        };
        let Value::String(s) = value else {
            return Err(invalid(row.name, format!("expected a string, got {}", preview_for_error(value))));
        };
        lua_hex_color(row.name, s).map(Some)
    }
}

/// A closed set of names, each one Rust value. [`keywords!`] declares one from an enum.
pub(crate) trait Keyword: Copy + 'static {
    const NAMES: &'static [&'static str];
    const VALUES: &'static [Self];

    fn find(name: &[u8]) -> Option<Self> {
        Self::NAMES.iter().position(|choice| choice.as_bytes() == name).map(|at| Self::VALUES[at])
    }

    /// The Lua name of this value.
    fn name(self) -> &'static str
    where
        Self: PartialEq,
    {
        Self::NAMES[Self::VALUES.iter().position(|value| *value == self).expect("every value has a name")]
    }
}

/// One of `E`'s names; the row's `Absent::Choice` when absent.
pub(crate) struct OneOf<E>(PhantomData<E>);

impl<E> LuaType for OneOf<E> {
    /// Nothing past the union the stubs build from [`Prop::CHOICES`].
    fn lua() -> String {
        String::new()
    }
}

impl<E: Keyword> Prop for OneOf<E> {
    type Out = E;
    const CHOICES: &'static [&'static str] = E::NAMES;
    fn read(row: &Property, value: Option<&Value>) -> Result<E, LayoutError> {
        let Some(value) = value else {
            return match row.absent {
                Absent::Choice(name) => Ok(E::find(name.as_bytes()).expect("a choice default is one of its choices")),
                _ => Err(invalid(row.name, format!("surface node requires `{}`", row.name))),
            };
        };
        let Value::String(s) = value else {
            return Err(invalid(row.name, format!("expected a string, got {}", preview_for_error(value))));
        };
        E::find(&s.as_bytes()).ok_or_else(|| {
            let got = s.to_str().ok();
            let got = got.as_deref().unwrap_or_default();
            invalid(row.name, crate::lua::marshal::expected_one_of(E::NAMES, got, &preview_for_error(value)))
        })
    }
}

/// An enum whose variants are a closed set of Lua names, each the variant in `snake_case`
/// (`OnDemand` is `"on_demand"`) unless written as `M = "M"`. Spelled in LuaCATS as the union of
/// its names.
macro_rules! keywords {
    ($(#[$attr:meta])* $vis:vis enum $name:ident { $($(#[$variant_attr:meta])* $variant:ident $(= $lua:literal)?),+ $(,)? }) => {
        $(#[$attr])*
        $vis enum $name { $($(#[$variant_attr])* $variant),+ }

        impl $crate::layout::node::prop::Keyword for $name {
            const NAMES: &'static [&'static str] = &[$($crate::layout::node::prop::keywords!(@name $variant $($lua)?)),+];
            const VALUES: &'static [Self] = &[$(Self::$variant),+];
        }

        impl $crate::lua::luacats::LuaType for $name {
            fn lua() -> String {
                <Self as $crate::layout::node::prop::Keyword>::NAMES
                    .iter()
                    .map(|name| format!("\"{name}\""))
                    .collect::<Vec<_>>()
                    .join("|")
            }
        }
    };
    (@name $variant:ident) => {{
        const BYTES: [u8; $crate::layout::node::prop::snake_len(stringify!($variant))] =
            $crate::layout::node::prop::snake(stringify!($variant));
        match std::str::from_utf8(&BYTES) {
            Ok(name) => name,
            Err(_) => unreachable!(),
        }
    }};
    (@name $variant:ident $lua:literal) => { $lua };
}
pub(crate) use keywords;

/// The length of `name` in `snake_case`: one `_` before each capital but the first.
pub(crate) const fn snake_len(name: &str) -> usize {
    let mut len = name.len();
    let mut at = 1;
    while at < name.len() {
        len += name.as_bytes()[at].is_ascii_uppercase() as usize;
        at += 1;
    }
    len
}

/// `name` in `snake_case`; `N` is its [`snake_len`].
pub(crate) const fn snake<const N: usize>(name: &str) -> [u8; N] {
    let mut out = [0; N];
    let (mut at, mut len) = (0, 0);
    while at < name.len() {
        let byte = name.as_bytes()[at];
        if at > 0 && byte.is_ascii_uppercase() {
            out[len] = b'_';
            len += 1;
        }
        out[len] = byte.to_ascii_lowercase();
        len += 1;
        at += 1;
    }
    out
}

/// A function the engine calls; its signature is the row's (`props!`'s `name(param: Type)` form).
pub(crate) struct Callback;

spelled!(Callback => Function::lua());

impl Prop for Callback {
    type Out = Option<Function>;
    fn read(row: &Property, value: Option<&Value>) -> Result<Option<Function>, LayoutError> {
        match value {
            None if row.absent == Absent::Required => {
                Err(invalid(row.name, format!("required for `{}`, got nothing", kind_of(row.kinds))))
            }
            None => Ok(None),
            Some(Value::Function(function)) => Ok(Some(function.clone())),
            Some(other) => Err(invalid(row.name, format!("expected a function, got {}", preview_for_error(other)))),
        }
    }
}

/// A `lock` property the role declares only to refuse: a lock surface covers every connected
/// output for exactly as long as the compositor holds the session locked (ADR-0042, ADR-0052
/// decision 2). A silent no-op is still an error, and a signal is refused like a literal.
pub(crate) struct Refused;

spelled!(Refused => "nil");

impl Prop for Refused {
    type Out = ();
    const REFUSED: bool = true;
    fn read(row: &Property, value: Option<&Value>) -> Result<(), LayoutError> {
        match value {
            None => Ok(()),
            Some(_) => Err(invalid(
                row.name,
                format!(
                    "a `lock` takes no `{}`: a lock surface covers every connected output, for exactly as long as the compositor holds \
                     the session locked, and none of that is the config's to set",
                    row.name
                ),
            )),
        }
    }
}
