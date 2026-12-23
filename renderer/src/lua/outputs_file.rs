//! `outputs_file(path)` names the file `mantle.outputs:keep()` writes. Like `icon_theme`, a call only
//! records; the path goes to the Supervisor once the evaluation is applied. It goes there without a
//! config that reads `mantle.outputs`, so kept settings are back before any settings panel opens.

use std::path::PathBuf;

use super::capability::CommandSender;
use mlua::Lua;

struct Declared(PathBuf);

/// The path the Supervisor was last told.
struct Sent(PathBuf);

pub fn register(lua: &Lua) -> mlua::Result<()> {
    super::luacats::lua_fn!(
        lua,
        /// Names the JSON file `mantle.outputs:keep()` writes, instead of the default one. What it holds is
        /// applied at once, before anything reads `mantle.outputs`.
        /// Call it while `shell.lua` loads: the last call wins, and a reload applies a change.
        /// [docs](https://anasgets111.github.io/mantle/guide/scripting.html#outputs_file)
        fn outputs_file(
            lua,
            /// A file path, absolute or `~/` under `$HOME`, not ending in `/`; otherwise raises.
            path: String,
        ) {
            let path = super::store::file_path("outputs_file", &path)?;
            lua.set_app_data(Declared(path.into()));
            Ok(())
        }
    )
}

/// Forgets the last evaluation's call, so removing it from the config takes effect.
pub(crate) fn begin_evaluation(lua: &Lua) {
    lua.remove_app_data::<Declared>();
}

/// Sends the applied evaluation's path when it differs from the last one sent. An undeclared `default`
/// that does not exist holds nothing to apply, so it starts nothing.
pub(crate) fn send(lua: &Lua, commands: &CommandSender, default: Option<PathBuf>) {
    let declared = lua.app_data_ref::<Declared>().map(|declared| declared.0.clone());
    let sent = lua.app_data_ref::<Sent>().map(|sent| sent.0.clone());
    let default = default.filter(|path| sent.is_some() || path.exists());
    let Some(path) = declared.or(default) else { return };
    if sent.as_ref() == Some(&path) {
        return;
    }
    commands.send_outputs_file(path.clone());
    lua.set_app_data(Sent(path));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lua::Loader;
    use shared::RendererFrame;

    #[test]
    fn each_applied_evaluation_sends_its_path_once_and_the_default_only_when_it_holds_something() {
        let loader = Loader::new(crate::lua::signal::DirtyFlag::new(), &std::env::temp_dir()).unwrap();
        let (tx, mut frames) = tokio::sync::mpsc::unbounded_channel();
        let commands = CommandSender::new(0, tx);
        let dir = tempfile::tempdir().unwrap();
        let default = dir.path().join("outputs.json");
        let mut run = |source: &str| {
            loader.evaluate(source).unwrap();
            send(loader.lua(), &commands, Some(default.clone()));
            let mut sent = Vec::new();
            while let Ok(frame) = frames.try_recv() {
                match frame {
                    RendererFrame::OutputsFile(path) => sent.push(path),
                    other => panic!("{other:?}"),
                }
            }
            sent
        };
        assert!(run("return {}").is_empty(), "nothing kept, nothing started");
        assert_eq!(run(r#"outputs_file("/a.json") outputs_file("/b.json") return {}"#), [PathBuf::from("/b.json")]);
        assert!(run(r#"outputs_file("/b.json") return {}"#).is_empty(), "unchanged");
        assert_eq!(run("return {}"), std::slice::from_ref(&default), "a removed call goes back to the default");

        let fresh = Loader::new(crate::lua::signal::DirtyFlag::new(), &std::env::temp_dir()).unwrap();
        fresh.evaluate("return {}").unwrap();
        std::fs::write(&default, "{}").unwrap();
        send(fresh.lua(), &commands, Some(default.clone()));
        assert!(frames.try_recv().is_ok(), "an existing default is applied unasked");
    }

    #[test]
    fn a_path_that_names_no_file_raises_at_the_call() {
        let loader = Loader::new(crate::lua::signal::DirtyFlag::new(), &std::env::temp_dir()).unwrap();
        for bad in ["outputs.json", "/tmp/", "/a/../b", ""] {
            let err = loader.evaluate(&format!("outputs_file({bad:?}) return {{}}")).unwrap_err().to_string();
            assert!(err.contains("outputs_file: "), "{bad}: {err}");
        }
    }
}
