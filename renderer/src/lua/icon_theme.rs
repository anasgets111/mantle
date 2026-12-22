//! `icon_theme(name)` declares an icon theme for this shell's own icons. Like `fonts`, a call only
//! records in `Lua::app_data`; the resolver takes it once the evaluation is applied, so a config that
//! fails keeps the theme on screen.

use mlua::Lua;

struct Declared(String);

pub fn register(lua: &Lua) -> mlua::Result<()> {
    super::luacats::lua_fn!(
        lua,
        /// Sets an icon theme for this shell alone, tried before the desktop's for every `icon` name. Apps and
        /// the desktop setting keep theirs. Call it while `shell.lua` loads: the last call wins, a reload applies
        /// a change, and removing the call goes back to the desktop's theme.
        /// [docs](https://anasgets111.github.io/mantle/guide/scripting.html#icon_theme)
        fn icon_theme(
            lua,
            /// The theme's directory name under `icons`, such as `"Papirus-Dark"`. An empty name or a path raises;
            /// a theme that isn't installed logs one warning and the desktop's theme draws.
            name: String,
        ) {
            if !crate::image::icons::is_theme_component(&name) {
                let got = super::marshal::preview_str(&name);
                return Err(mlua::Error::runtime(format!("icon_theme: name must be an icon theme's directory name, got {got}")));
            }
            lua.set_app_data(Declared(name));
            Ok(())
        }
    )
}

/// Forgets the last evaluation's call, so removing it from the config takes effect.
pub(crate) fn begin_evaluation(lua: &Lua) {
    lua.remove_app_data::<Declared>();
}

/// The theme the last evaluation declared.
pub fn declared(lua: &Lua) -> Option<String> {
    lua.app_data_ref::<Declared>().map(|declared| declared.0.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lua::Loader;

    #[test]
    fn each_evaluation_declares_its_own_theme_and_the_last_call_wins() {
        let loader = Loader::new(crate::lua::signal::DirtyFlag::new(), &std::env::temp_dir()).unwrap();
        loader.evaluate(r#"icon_theme("Papirus") icon_theme("Tela") return {}"#).unwrap();
        assert_eq!(declared(loader.lua()).as_deref(), Some("Tela"));
        loader.evaluate("return {}").unwrap();
        assert_eq!(declared(loader.lua()), None, "a removed call");
        for bad in [r#""""#, r#""../Tela""#, r#""/usr/share/icons/Tela""#, "{}"] {
            let err = loader.evaluate(&format!("icon_theme({bad}) return {{}}")).unwrap_err().to_string();
            assert!(err.contains("shell.lua:1: icon_theme: "), "{bad}: {err}");
        }
    }
}
