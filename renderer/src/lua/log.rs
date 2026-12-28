//! `log` global table (ADR-0245): config diagnostics through `shared::log`.

use mlua::{Lua, Value, Variadic};
use shared::log::Level;

/// `print`'s join, so a `print` becomes `log.info` unchanged. Lossy, since `string.sub` cuts bytes.
fn message(args: Variadic<Value>) -> mlua::Result<String> {
    let text = |arg: &Value| match arg {
        Value::String(text) => Ok(text.to_string_lossy()),
        other => other.to_string(),
    };
    Ok(args.iter().map(text).collect::<mlua::Result<Vec<_>>>()?.join("\t"))
}

/// `log.<name>` at `level`; `log.error`'s doc is the one they share.
macro_rules! level {
    ($lua:expr, $name:ident, $level:expr, $(#[doc = $doc:literal])*) => {
        super::luacats::lua_fn!(
            $lua,
            $(#[doc = $doc])*
            /// [docs](https://anasgets111.github.io/mantle/guide/scripting.html#log)
            fn log.$name(_lua, args: Variadic<Value>) {
                shared::log::emit($level, "config", format_args!("{}", message(args)?));
                Ok(())
            }
        )
    };
}

/// Lua's `warn` pieces joined into one line. On by default, unlike stock Lua: a config that calls
/// `warn` wants it read. `@on`/`@off` still toggle it; other `@` controls are ignored, as in Lua.
#[derive(Default)]
struct Warnings {
    off: bool,
    line: String,
}

impl Warnings {
    /// The line to log once `piece` completes a message.
    fn take(&mut self, piece: &str, incomplete: bool) -> Option<String> {
        self.line.push_str(piece);
        if incomplete {
            return None;
        }
        let line = std::mem::take(&mut self.line);
        match line.as_str() {
            "@on" => self.off = false,
            "@off" => self.off = true,
            _ if line.starts_with('@') || self.off => {}
            _ => return Some(line),
        }
        None
    }
}

pub fn register(lua: &Lua) -> mlua::Result<()> {
    // mlua's state has no warn function (`luaL_newstate` would install one), so `warn` went nowhere.
    let warnings = std::cell::RefCell::new(Warnings::default());
    lua.set_warning_function(move |_, piece, incomplete| {
        if let Some(line) = warnings.borrow_mut().take(piece, incomplete) {
            shared::log::emit(Level::Warn, "config", format_args!("{line}"));
        }
        Ok(())
    });
    super::luacats::lua_table!(lua, log)?;
    level!(
        lua,
        error,
        Level::Error,
        /// Writes a stamped line at this level, arguments joined like `print`'s (ADR-0245). Every level
        /// prints by default; filter with `MANTLE_LOG=config=warn` or `config=off`.
    )?;
    level!(lua, warn, Level::Warn,)?;
    level!(lua, info, Level::Info,)?;
    level!(lua, debug, Level::Debug(1),)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_string_cut_inside_a_character_logs_instead_of_raising() {
        let lua = Lua::new();
        let args = lua.load(r"return 'a\xff', 1, nil").eval::<Variadic<Value>>().unwrap();
        assert_eq!(message(args).unwrap(), "a\u{fffd}\t1\tnil");
    }
}
