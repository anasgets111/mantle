//! Lua VM bootstrap and loader (`CONTEXT.md`, Loader): evaluates `shell.lua` into top-level `panel`
//! nodes and topology for a generation's first evaluation and every re-evaluation.
//! `Loader::evaluate_file` reads `~/.config/mantle/shell.lua` (`shared::shell_lua_path`); the
//! client reaches it through `surfaces::evaluate_and_specs` on startup and every
//! Supervisor-triggered `Reevaluate`.
pub mod action;
pub mod calls;
pub mod capability;
pub mod file;
pub(crate) mod focus;
pub mod fonts;
pub mod fuzzy;
pub(crate) mod hint;
pub mod icon_theme;
pub mod idle;
pub mod json;
pub(crate) mod location;
pub mod log;
pub(crate) mod luacats;
pub mod marshal;
pub mod namespace;
pub mod nodes;
pub mod outputs_file;
pub mod palette;
pub mod process;
pub mod scheme;
pub mod session_process;
pub mod signal;
pub mod store;
pub mod surfaces;
pub mod timer;
pub(crate) mod toplevel;

pub(crate) use location::{call_logged, describe, forget_raised, report_raised, warn_raised};
pub use nodes::VirtualNode;
use std::cell::RefCell;

use mlua::{Lua, Table, Value};

/// `T`'s app data, inserted as `T::default()` on first use.
pub(crate) fn app_data_or_default<T: Default + 'static>(lua: &Lua) -> mlua::AppDataRefMut<'_, T> {
    if lua.app_data_ref::<T>().is_none() {
        lua.set_app_data(T::default());
    }
    lua.app_data_mut::<T>().expect("inserted above")
}

/// Config VM libraries, explicit instead of `StdLib::ALL_SAFE` (ADR-0048). Lua runs on the Wayland
/// thread (ADR-0039), so `io.read` or `os.execute` would freeze every monitor; the instruction
/// cap cannot catch a parked syscall (ADR-0021). `IO` is absent; `OS` remains for [`restrict_os`]'s
/// four safe calls. The base library's `dofile` and `loadfile` read files too, and no flag drops
/// them, so [`Loader::new`] removes them.
fn config_stdlib() -> mlua::StdLib {
    mlua::StdLib::COROUTINE
        | mlua::StdLib::TABLE
        | mlua::StdLib::STRING
        | mlua::StdLib::UTF8
        | mlua::StdLib::MATH
        | mlua::StdLib::PACKAGE
        | mlua::StdLib::OS
}

/// Replaces `os` with an allowlist of ADR-0048's four non-blocking, process-local calls, copying
/// the real functions so `os.date` keeps its strftime surface; bars use it, so `OS` cannot be
/// removed wholesale. Their signatures are declared, not Rust's: Lua's own C functions implement
/// them. Also replace `package.loaded.os`: `require` reads its own reference there, so changing
/// only the global hands the library back through `require("os")`. `io` is absent from
/// [`config_stdlib`], so only `os` needs this second replacement.
fn restrict_os(lua: &Lua) -> mlua::Result<()> {
    let full: Table = lua.globals().get("os")?;
    let kept = lua.create_table()?;
    luacats::lua_table!(
        lua,
        /// [docs](https://anasgets111.github.io/mantle/guide/runtime.html#the-vm)
        /// Only these four calls exist; the rest of `os` is removed (ADR-0048).
        os: oslib = &kept
    )?;
    luacats::lua_fn!(
        lua,
        /// @overload fun(format: "*t"|"!*t", time?: integer): table
        fn os.date(
            /// `strftime` directives, default `"%c"`; `"*t"` returns a table instead. A leading `!` reads UTC.
            format: Option<String>,
            /// Unix seconds, default now.
            time: Option<i64>,
        ) -> String = full.get::<Value>("date")?
    )?;
    luacats::lua_fn!(
        lua,
        fn os.time(
            /// An `os.date("*t")`-shaped table, default now.
            t: Option<Table>,
        ) -> /// Unix seconds, wall clock.
        i64 = full.get::<Value>("time")?
    )?;
    luacats::lua_fn!(
        lua,
        fn os.clock() -> /// CPU seconds this process has used; not elapsed time.
        f64 = full.get::<Value>("clock")?
    )?;
    luacats::lua_fn!(
        lua,
        fn os.getenv(name: String) -> /// The shell's environment variable, `nil` when unset.
        Option<String> = full.get::<Value>("getenv")?
    )?;
    lua.globals().get::<Table>("package")?.get::<Table>("loaded")?.set("os", &kept)
}

/// What `lua-meta` says above a [`define`]d global's declaration: [`luacats::lua_fn!`]'s
/// signature, or [`luacats::lua_table!`]'s `///` block and class.
#[derive(Clone, Copy)]
#[cfg_attr(not(test), expect(dead_code, reason = "read by the globals golden, a test"))]
pub(crate) enum Stub {
    Fn(&'static luacats::Signature),
    Table { doc: &'static str, class: Option<&'static str> },
}

/// Every [`define`] so far, in order.
#[cfg(test)]
#[derive(Default)]
struct Stubs(Vec<(String, Stub)>);

/// Sets global `path`, or member `table.name` of an already defined global table, and records
/// `stub`, the LuaCATS `just stubs` writes above its declaration in `lua-meta`: `path = {}` for a
/// table, else `function path(<its parameters>) end`. The one way to add a global, so the stubs
/// cannot miss one; [`luacats::lua_fn!`] and [`luacats::lua_table!`] call it.
#[cfg_attr(not(test), expect(unused_variables))]
pub(crate) fn define(lua: &Lua, path: &str, stub: Stub, value: impl mlua::IntoLua) -> mlua::Result<()> {
    let value = value.into_lua(lua)?;
    #[cfg(test)]
    app_data_or_default::<Stubs>(lua).0.push((path.to_string(), stub));
    match path.split_once('.') {
        Some((table, name)) => lua.globals().get::<Table>(table)?.set(name, value),
        None => lua.globals().set(path, value),
    }
}

/// Points `require` only at the config directory (ADR-0047 decision 1), replacing Lua's default
/// `/usr/local/share/lua/5.4/?.lua;...;./?.lua;./?/init.lua`. System entries let installed modules
/// shadow config modules; `./` uses an unset Supervisor working directory, and a split config broke
/// under systemd despite passing by-hand runs. A user path list is the luarocks upgrade path, not a
/// silent restoration. `package.cpath` stays untouched: safe mode replaces C searchers and makes
/// `package.loadlib` raise, so stale `cpath` loads nothing.
///
/// `package.path` has no escape syntax: non-UTF-8 paths substitute lossily, `;` splits an entry,
/// and `?` is replaced along with the real marker. No startup check for `$XDG_CONFIG_HOME/mantle`.
fn point_package_path_at(lua: &Lua, config_dir: &std::path::Path) -> mlua::Result<()> {
    let dir = config_dir.display();
    lua.globals().get::<Table>("package")?.set("path", format!("{dir}/?.lua;{dir}/?/init.lua"))
}

/// Registry key of the globals as they were before the first evaluation.
const ENGINE_GLOBALS: &str = "mantle.engine_globals";

/// Owns one generation's Lua VM. Each `Loader::evaluate` call freshly evaluates `source`; it is not
/// incremental.
pub struct Loader {
    lua: Lua,
    /// `mantle.idle` thresholds, cleared before every evaluation. `Option` covers `Loader::new`
    /// running before `lua::namespace::build` creates the registry (`None` in tests); `RefCell`
    /// permits the one post-construction registration.
    idle: RefCell<Option<idle::IdleRegistry>>,
    /// Standard-library keys in `package.loaded`, captured before config runs for
    /// [`Loader::forget_config_modules`] to subtract. Capturing tracks [`config_stdlib`] changes;
    /// hardcoding could evict a newly added standard module.
    standard_modules: std::collections::HashSet<String>,
    /// What [`location::chunk_name`] names `shell.lua` relative to.
    config_dir: std::path::PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum LoaderError {
    /// `shell.lua` failed to parse or raised during evaluation. Lua's message starts with the file
    /// and line, so the variant adds nothing in front of it.
    #[error("{}", describe(.0))]
    Eval(#[from] mlua::Error),
    /// Clean evaluation returned neither a root-role surface nor an array. Empty array and no
    /// return are valid: a config may declare no surfaces (ADR-0070 decision 7).
    #[error("shell.lua's top-level return must be a `panel` node or an array of them: {0}")]
    InvalidTopLevelReturn(String),
    /// [`Loader::evaluate_file`] could not read `shell.lua` (missing file, permissions).
    #[error("failed to read shell.lua: {0}")]
    Io(#[from] std::io::Error),
    /// A top-level node with a property or topology error of its own (`id`/`layer`/`anchor`/`output`),
    /// already prefixed with its `file:line`; distinct from [`Self::InvalidTopLevelReturn`].
    #[error("{0}")]
    Invalid(String),
}

/// One `Loader::evaluate` result: top-level `panel` nodes with topology
/// (`id`/`layer`/`anchor`/`output`/`exclusive_zone`) directly in `properties`, so the Watcher can diff
/// them without walking into `child`.
#[derive(Debug)]
pub struct LoadOutput {
    pub surfaces: Vec<VirtualNode>,
}

/// How [`Loader::register_registries`] finishes off-thread calls.
pub enum RegistryMode {
    /// A running generation: finished calls wake the Wayland loop.
    Live(crate::wake::Waker),
    /// `mantle check`: nothing polls, and `file` never writes the user's files.
    Check,
}

/// The registries behind `process`, `palette` and `file`, for the client to poll and cancel.
pub struct Registries {
    pub process: process::ProcessRegistry,
    pub palette: palette::PaletteRegistry,
    pub file: file::FileRegistry,
}

impl Loader {
    /// Threads the generation's one scene-dirty flag (ADR-0044 decision 2) into `state(name,
    /// initial)`, so `:set()` and capability pushes dirty the same scene. `require` searches only
    /// `config_dir` ([`point_package_path_at`]).
    pub fn new(dirty: signal::DirtyFlag, config_dir: &std::path::Path) -> mlua::Result<Self> {
        let lua = Lua::new_with(config_stdlib(), mlua::LuaOptions::default())?;
        for blocking in ["dofile", "loadfile"] {
            lua.globals().set(blocking, Value::Nil)?;
        }
        // Pause 150, not 200: the heap peaks at 1.5x live instead of 2x, for twice the cycles over
        // a live set of a few MiB. Incremental, not generational, keeps weak-table timing as tested.
        lua.gc_set_mode(mlua::state::GcMode::Incremental(mlua::state::GcIncParams::default().pause(150)));
        restrict_os(&lua)?;
        point_package_path_at(&lua, config_dir)?;
        location::name_required_chunks_relatively(&lua, config_dir)?;
        nodes::register_node_constructors(&lua)?;
        action::register(&lua)?;
        json::register(&lua)?;
        log::register(&lua)?;
        fonts::register(&lua, config_dir)?;
        icon_theme::register(&lua)?;
        outputs_file::register(&lua)?;
        fuzzy::register(&lua)?;
        focus::register(&lua)?;
        toplevel::register(&lua, dirty.clone())?;
        signal::register(&lua, dirty)?;
        store::register(&lua)?;
        session_process::register(&lua)?;
        timer::register(&lua)?;
        let standard_modules = loaded_module_names(&lua)?;
        Ok(Loader { lua, standard_modules, idle: RefCell::new(None), config_dir: config_dir.to_path_buf() })
    }

    /// Test-only evaluation under the generic `shell.lua` chunk name; production has a real path.
    #[cfg(test)]
    pub fn evaluate(&self, source: &str) -> Result<LoadOutput, LoaderError> {
        self.evaluate_named(source, "shell.lua")
    }

    /// Reads and evaluates the real `shell.lua` path.
    pub fn evaluate_file(&self, path: &std::path::Path) -> Result<LoadOutput, LoaderError> {
        let source = std::fs::read_to_string(path)?;
        self.evaluate_named(&source, &location::chunk_name(&self.config_dir, path))
    }

    /// Names the chunk in config errors; without it mlua names this Rust call site. Leading `@`
    /// marks a file path (`lua_Debug.source`); without it Lua renders `[string "..."]` and
    /// truncates the path before the filename.
    fn evaluate_named(&self, source: &str, name: &str) -> Result<LoadOutput, LoaderError> {
        self.restore_engine_globals()?;
        self.forget_config_modules()?;
        // Callbacks belong to the tree this evaluation replaces (`lua::idle`'s module doc).
        if let Some(idle) = self.idle.borrow().as_ref() {
            idle.forget_thresholds();
        }
        signal::begin_evaluation(&self.lua);
        focus::begin_evaluation(&self.lua);
        icon_theme::begin_evaluation(&self.lua);
        outputs_file::begin_evaluation(&self.lua);
        let value: Value = self.lua.load(source).set_name(format!("@{name}")).eval()?;
        Ok(LoadOutput { surfaces: collect_surfaces(value)? })
    }

    /// The VM for resolving a `Signal` (ADR-0044 decision 1); `layout::Scene::apply` needs it for
    /// `signal::Signal::get_value`.
    pub fn lua(&self) -> &Lua {
        &self.lua
    }

    /// Registers the globals whose calls post to a per-generation registry: `process`, `palette`
    /// and `file`. A start and `mantle check` both call this, so a global added here exists in both.
    pub fn register_registries(
        &self,
        commands: &capability::CommandSender,
        mode: RegistryMode,
    ) -> mlua::Result<Registries> {
        let (waker, file) = match mode {
            RegistryMode::Live(waker) => (Some(waker.clone()), file::FileRegistry::new(Some(waker))),
            RegistryMode::Check => (None, file::FileRegistry::checking()),
        };
        let registries = Registries {
            process: process::ProcessRegistry::new(commands.clone()),
            palette: palette::PaletteRegistry::new(waker),
            file,
        };
        process::register(&self.lua, registries.process.clone())?;
        palette::register(&self.lua, registries.palette.clone())?;
        file::register(&self.lua, registries.file.clone())?;
        Ok(registries)
    }

    /// Gives the loader the `mantle.idle` registry from `lua::namespace::build`, so
    /// [`Self::evaluate_file`] clears thresholds before re-running `shell.lua`. The member is a
    /// namespace field; `process` is a global.
    pub(crate) fn register_idle(&self, registry: idle::IdleRegistry) {
        *self.idle.borrow_mut() = Some(registry);
    }

    /// Copies the globals before the first evaluation and writes them back before each later one, so
    /// a config that assigned over `text` or `type` works again once it stops. Globals only the
    /// config set stay.
    fn restore_engine_globals(&self) -> mlua::Result<()> {
        let globals = self.lua.globals();
        let (from, to) = match self.lua.named_registry_value::<Option<Table>>(ENGINE_GLOBALS)? {
            Some(engine) => (engine, globals),
            None => {
                let engine = self.lua.create_table()?;
                self.lua.set_named_registry_value(ENGINE_GLOBALS, &engine)?;
                (globals, engine)
            }
        };
        from.for_each(|name: Value, value: Value| to.raw_set(name, value))
    }

    /// What [`Self::restore_engine_globals`] is about to overwrite, `nil` included; nothing before the
    /// first evaluation.
    fn save_engine_globals(&self) -> mlua::Result<Vec<(Value, Value)>> {
        let Some(engine) = self.lua.named_registry_value::<Option<Table>>(ENGINE_GLOBALS)? else {
            return Ok(Vec::new());
        };
        let globals = self.lua.globals();
        engine
            .pairs::<Value, Value>()
            .map(|pair| pair.and_then(|(name, _)| Ok((name.clone(), globals.raw_get(name)?))))
            .collect()
    }

    /// Drops config-owned `package.loaded` modules, preserving the standard library (ADR-0047
    /// decision 2). One VM per generation (ADR-0044 decision 4) and name-based `require` caching
    /// would otherwise make an edited `widgets/clock.lua` silently stale. Collect names before
    /// removal: mlua's iterator holds the table, so clearing during traversal would mutate what it
    /// reads.
    fn forget_config_modules(&self) -> mlua::Result<()> {
        let loaded = self.lua.globals().get::<Table>("package")?.get::<Table>("loaded")?;
        let stale: Vec<String> = loaded
            .pairs::<String, Value>()
            .filter_map(Result::ok)
            .map(|(name, _)| name)
            .filter(|name| !self.standard_modules.contains(name))
            .collect();
        for name in stale {
            loaded.set(name, Value::Nil)?;
        }
        Ok(())
    }
}

/// `package.loaded` names at the end of [`Loader::new`], before config modules exist.
fn loaded_module_names(lua: &Lua) -> mlua::Result<std::collections::HashSet<String>> {
    lua.globals()
        .get::<Table>("package")?
        .get::<Table>("loaded")?
        .pairs::<String, Value>()
        .map(|pair| pair.map(|(name, _)| name))
        .collect()
}

/// Explains the "surface N is a X" case a config author cannot see by reading the file:
/// `return { require(a), require(b) }` is a three-element list ending in a string.
const REQUIRE_RETURNS_TWO_VALUES: &str = ". If that element came from a `require` in the last \
position of this table, note that Lua 5.4's `require` returns the module *and* its file path, and a \
call in last position expands to both: bind it to a local first";

fn collect_surfaces(value: Value) -> Result<Vec<VirtualNode>, LoaderError> {
    let table = match value {
        Value::Table(t) => t,
        // Legal (ADR-0070 decision 7): no `return` is Lua's `nil`.
        Value::Nil => return Ok(Vec::new()),
        other => {
            return Err(LoaderError::InvalidTopLevelReturn(format!(
                "expected a table, got {}",
                crate::lua::marshal::preview_for_error(&other)
            )));
        }
    };

    if table.contains_key("kind")? {
        return Ok(vec![surface(&table)?]);
    }

    // Type-check each element as `Value`, so the error names the element and what it was; a hole
    // reads as `nil` rather than ending the list.
    let entries = marshal::list_entries(&table)
        .map_err(|detail| LoaderError::InvalidTopLevelReturn(format!("the surface list: {detail}")))?;
    let mut surfaces = Vec::new();
    for (index, entry) in entries.into_iter().enumerate() {
        let entry = match entry {
            Value::Table(entry) => entry,
            Value::Nil => {
                return Err(LoaderError::InvalidTopLevelReturn(format!(
                    "surface {} is nil: the variable or module it names holds no node",
                    index + 1
                )));
            }
            other => {
                return Err(LoaderError::InvalidTopLevelReturn(format!(
                    "surface {} is {}, not a node{}",
                    index + 1,
                    marshal::a_type(&other),
                    REQUIRE_RETURNS_TWO_VALUES
                )));
            }
        };
        surfaces.push(surface(&entry)?);
    }
    Ok(surfaces)
}

/// Admits all four root roles (ADR-0040 decision 1). Declaration and Wayland-object lifetime are
/// separate (ADR-0052 decision 2): `lock` owns no surface until the compositor sends `locked`, but
/// rejecting it would leave the authored lock-screen `child` nowhere legal to write.
fn surface(table: &Table) -> Result<VirtualNode, LoaderError> {
    let node = nodes::deserialize_lua_table(table).map_err(|err| {
        let site = nodes::site_of(table);
        match &err {
            nodes::DeserializeError::UnsupportedKind(kind) => not_a_surface(kind),
            nodes::DeserializeError::UnknownProperty { kind, .. } => {
                LoaderError::Invalid(location::Site::lead(site, format!("{kind}: {err}")))
            }
            _ => LoaderError::InvalidTopLevelReturn(location::Site::lead(site, err)),
        }
    })?;
    match node.kind {
        "panel" | "window" | "popup" | "lock" => Ok(node),
        other => Err(not_a_surface(other)),
    }
}

/// The catch-all teaches the roster; omitting `lock` reads as "not built yet".
fn not_a_surface(kind: &str) -> LoaderError {
    LoaderError::InvalidTopLevelReturn(format!(
        "top-level node must be `panel`, `window`, `popup` or `lock`, got {}",
        crate::lua::marshal::preview_str(kind)
    ))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A fresh VM with one module's `register` applied and nothing else.
    pub(crate) fn lua_registered(register: impl FnOnce(&mlua::Lua) -> mlua::Result<()>) -> mlua::Lua {
        let lua = mlua::Lua::new();
        register(&lua).unwrap();
        lua
    }

    /// Minimal loader for tests that do not `require`; evaluates `setup` above a `panel` and reads
    /// back a global. A node would reject a probe key no `node::properties` field declares.
    pub(crate) fn probe<T: mlua::FromLua>(loader: &Loader, setup: &str, name: &str) -> T {
        loader.evaluate(&format!("{setup}\nreturn panel {{ id = \"bar\", layer = \"top\" }}")).unwrap();
        loader.lua().globals().get(name).unwrap()
    }

    fn test_loader() -> Loader {
        Loader::new(signal::DirtyFlag::new(), &std::env::temp_dir()).unwrap()
    }

    /// `?/init.lua`: `require "widgets"` resolves a directory as well as a file.
    #[test]
    fn require_resolves_a_directory_through_its_init_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("widgets")).unwrap();
        std::fs::write(dir.path().join("widgets/init.lua"), r#"return { label = "index" }"#).unwrap();
        let loader = Loader::new(signal::DirtyFlag::new(), dir.path()).unwrap();

        let label: String = loader.lua().load(r#"return require("widgets").label"#).eval().unwrap();
        assert_eq!(label, "index");
    }

    #[test]
    fn package_path_reaches_nowhere_but_the_config_directory() {
        let dir = tempfile::tempdir().unwrap();
        let loader = Loader::new(signal::DirtyFlag::new(), dir.path()).unwrap();

        let path: String = loader.lua().load("return package.path").eval().unwrap();
        let prefix = dir.path().display().to_string();
        for entry in path.split(';') {
            assert!(entry.starts_with(&prefix), "`{entry}` resolves outside the config directory");
        }
    }

    /// ADR-0047 decision 2 / ADR-0044 decision 4: without clearing module cache, reload runs
    /// `shell.lua` against a stale required module and silently does nothing.
    #[test]
    fn a_re_evaluation_sees_an_edited_required_module_rather_than_the_cached_one() {
        let dir = tempfile::tempdir().unwrap();
        let module = dir.path().join("theme.lua");
        std::fs::write(&module, r#"return { accent = "first" }"#).unwrap();
        let loader = Loader::new(signal::DirtyFlag::new(), dir.path()).unwrap();
        let source = r#"return panel { id = "bar", layer = "top", background = require("theme").accent }"#;

        let first = loader.evaluate(source).unwrap();
        assert_eq!(accent(&first), "first");

        std::fs::write(&module, r#"return { accent = "second" }"#).unwrap();
        let second = loader.evaluate(source).unwrap();
        assert_eq!(
            accent(&second),
            "second",
            "the re-evaluation ran against the cached module, so the edit did nothing"
        );
    }

    /// The idle half: callbacks belong to the replaced tree, so retaining them would run the old
    /// config's `on_idle` once more per reload forever (`lua::idle`).
    #[test]
    fn a_re_evaluation_drops_the_idle_thresholds_the_previous_one_registered() {
        let dir = tempfile::tempdir().unwrap();
        let loader = Loader::new(signal::DirtyFlag::new(), dir.path()).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let commands = capability::CommandSender::new(0, tx);
        let (idle_state, _idle_handle) =
            capability::Capability::new("idle", signal::DirtyFlag::new(), commands.clone());
        let registry = idle::IdleRegistry::new(idle_state);
        loader.lua().globals().set("idle", registry.member()).unwrap();
        loader.register_idle(registry.clone());
        let source = r#"
            runs = (runs or 0)
            idle:register_threshold(30, function() runs = runs + 1 end, function() end)
            return panel { id = "bar", layer = "top" }
        "#;

        loader.evaluate(source).unwrap();
        loader.evaluate(source).unwrap();
        registry.dispatch_event(30, shared::IdleState::Idled);

        assert_eq!(
            loader.lua().load("return runs").eval::<i64>().unwrap(),
            1,
            "the second evaluation stacked a second copy of the callback on the same threshold"
        );
    }

    #[test]
    fn a_re_evaluation_gets_back_the_engine_globals_the_last_one_overwrote() {
        let (dir, loader) = engine_loader();
        loader.evaluate("text, mantle, type, package, mine = 'x', nil, 1, {}, 'kept' return {}").unwrap();
        loader
            .evaluate(
                r#"assert(mine == "kept" and type(mantle) == "table")
                local base = text
                function text(p) return base(p) end
                wrapper, print = text, nil
                return panel { id = "bar", layer = "top", child = text { content = "hi" } }"#,
            )
            .unwrap();
        // The scene still up after a failed save keeps calling the config's own.
        let path = dir.path().join("shell.lua");
        for broken in ["text = 1 error('broken')", "return { lock { id = 'a' }, lock { id = 'b' } }"] {
            std::fs::write(&path, broken).unwrap();
            assert!(surfaces::evaluate_and_specs(&loader, &path).is_err());
            assert!(loader.lua().load("return text == wrapper and print == nil").eval::<bool>().unwrap(), "{broken}");
        }
    }

    fn accent(output: &LoadOutput) -> String {
        output.surfaces[0].properties.get("background").unwrap().as_string().unwrap().to_string_lossy().to_string()
    }

    #[test]
    fn a_non_node_in_the_surface_list_names_which_element_and_what_it_was() {
        let loader = test_loader();
        let err = loader
            .evaluate(r#"return { panel { id = "bar", layer = "top" }, "/home/me/.config/mantle/widgets/lock.lua" }"#)
            .unwrap_err();

        assert!(
            matches!(err, LoaderError::InvalidTopLevelReturn(_)),
            "a bad element is a bad return, not an evaluation failure: {err:?}"
        );
        let message = err.to_string();
        assert!(message.contains("surface 2"), "the message has to say which element: {message}");
        assert!(message.contains("string"), "the message has to say what it got: {message}");
        assert!(message.contains("require"), "the message has to name the cause a config author cannot see: {message}");
    }

    /// A module that returns nothing leaves a hole; the surfaces after it must not vanish silently.
    #[test]
    fn a_nil_in_the_surface_list_names_its_index_instead_of_dropping_what_follows() {
        let loader = test_loader();
        let err = loader
            .evaluate(
                r#"local missing
return { panel { id = "a", layer = "top" }, missing, panel { id = "c", layer = "top" } }"#,
            )
            .unwrap_err();

        let message = err.to_string();
        assert!(matches!(err, LoaderError::InvalidTopLevelReturn(_)), "{err:?}");
        assert!(message.contains("surface 2 is nil"), "{message}");
    }

    /// Whether `expr` evaluates to `nil` in the config environment.
    fn absent(loader: &Loader, expr: &str) -> bool {
        loader.lua().load(format!("return ({expr}) == nil")).eval().unwrap()
    }

    /// ADR-0048: these block Wayland dispatch, and the CPU cap cannot catch a parked syscall.
    #[test]
    fn the_config_vm_has_no_blocking_stdlib_call_left_to_stall_wayland_dispatch() {
        let loader = test_loader();
        assert!(absent(&loader, "io"), "the whole of `io` goes, io.open and io.popen included");
        for call in
            ["dofile", "loadfile", "os.execute", "os.exit", "os.remove", "os.rename", "os.tmpname", "os.setlocale"]
        {
            assert!(
                absent(&loader, call),
                "`{call}` blocks or kills the render thread and has no business in a config"
            );
        }
    }

    /// `lua-meta/globals.lua` and `signals.lua`, rendered from every [`define`] a started engine made:
    /// `signals.lua` takes the reactive layer's, `globals.lua` the rest. An engine global set without
    /// `define` fails too.
    #[test]
    fn the_generated_globals_stubs_match_what_is_checked_in() {
        let (_dir, loader) = engine_loader();
        let lua = loader.lua();
        let defined = lua.app_data_ref::<Stubs>().unwrap().0.clone();
        let paths: std::collections::BTreeSet<&str> = defined.iter().map(|(path, ..)| path.as_str()).collect();

        let stdlib = Lua::new_with(config_stdlib(), mlua::LuaOptions::default()).unwrap();
        for (name, value) in lua.globals().pairs::<String, Value>().map(Result::unwrap) {
            let defined = paths.contains(name.as_str());
            if !defined && stdlib.globals().contains_key(name.as_str()).unwrap() {
                continue;
            }
            // Node constructors and `mantle` belong to `nodes.lua` and `mantle.lua`; a removed kind to none.
            let is_node = || {
                let node = lua.load(format!("return {name} {{}}")).eval::<Table>();
                node.and_then(|node| node.get::<String>("kind")).is_ok_and(|kind| kind == name)
            };
            let removed = name == nodes::REMOVED_KIND.0;
            assert!(defined || name == "mantle" || removed || is_node(), "`{name}` was set without `define`");
            if let Value::Table(members) = value
                && defined
            {
                for (key, _) in members.pairs::<String, Value>().map(Result::unwrap) {
                    assert!(
                        paths.contains(format!("{name}.{key}").as_str()),
                        "`{name}.{key}` was set without `define`"
                    );
                }
            }
        }

        let reactive = Lua::new();
        signal::register(&reactive, signal::DirtyFlag::new()).unwrap();
        store::register(&reactive).unwrap();
        let reactive: Vec<String> =
            reactive.app_data_ref::<Stubs>().unwrap().0.iter().map(|(path, ..)| path.clone()).collect();
        let (signals, globals): (Vec<_>, Vec<_>) = defined.iter().partition(|(path, ..)| reactive.contains(path));
        let mut files = Vec::new();
        for (file, header, stubs) in
            [("globals.lua", GLOBALS_HEADER, globals), ("signals.lua", SIGNALS_HEADER, signals)]
        {
            let mut rendered = header.replace("{DOCS}", shared::DOCS_URL);
            let mut declared = Vec::new();
            for (path, stub) in stubs {
                rendered += &match stub {
                    Stub::Table { doc, class } => {
                        let doc = luacats::comment(doc);
                        let class = class.map(|class| format!("---@class {class}\n")).unwrap_or_default();
                        format!("\n{doc}{class}{path} = {{}}\n")
                    }
                    Stub::Fn(signature) => {
                        let mut classes = Vec::new();
                        signature.classes(&mut classes);
                        classes.retain(|class| !declared.contains(class));
                        declared.extend(classes.iter().cloned());
                        let classes: String = classes.iter().map(|class| format!("{class}\n")).collect();
                        format!("\n{classes}{}function {path}({}) end\n", signature.stub(), signature.names())
                    }
                };
            }
            files.push((format!("lua-meta/{file}"), rendered));
        }
        shared::check_generated(&files);
    }

    /// Hand-written: no one registration owns what the whole file shares.
    const GLOBALS_HEADER: &str = r#"---@meta
-- Engine globals outside the reactive layer, and the restricted `os` (ADR-0048).
-- Generated by `just stubs` from each global's Rust signature and `///` docs (`lua::luacats`).
-- The VM has no `io`, `debug`, FFI, `dofile` or `loadfile`.
"#;

    /// Hand-written: `Signal<T>` backs every signal and capability, and `Bound` is LuaLS-only, so
    /// neither has a registration to live beside.
    const SIGNALS_HEADER: &str = r#"---@meta
-- The reactive layer: `Signal` and the globals that create one (ADR-0044).
-- Generated by `just stubs` from each global's Rust signature and `///` docs (`lua::luacats`).

---[docs]({DOCS}guide/signals.html#reference)
---@class Signal<T>: userdata
---A read-only reactive `T`. Pass the signal itself to a node property to keep it live; `:get()` is a
---snapshot. `set` works only on a `state`, and `reveal`, `scroll_to` and `scroll_by` only on a
---`scroll`; elsewhere they raise.
---Stub note: `: userdata` keeps tables out of signal-typed slots, and methods must stay `---@field`s
---or `T` does not bind in callbacks. A subclass names `userdata` again: LuaLS does not follow a
---generic parent such as `Signal<number>` when checking assignment.
---@field get fun(self: Signal<T>): T The value now.
---@field map fun(self: Signal<T>, fn: fun(value: T): any): Signal<any> A derived signal of `fn(value)`. `fn` must be side-effect free and runs under the shared Lua CPU budget (ADR-0021). ponytail: returns `Signal<any>`, since a `---@field` cannot bind a second type parameter; only one hop is typed.
---@field on_change fun(self: Signal<T>, fn: fun(current: T, previous: T)) On a `:map`, `computed` or `persistent_table` key: runs `fn` before the next layout pass when a source's write changes the value; not on registration (ADR-0288). Same rounds, budget and reload rules as a state's. `nil` on `delay`, `pulse` and the per-node signals.

---A node property value: a literal or a signal carrying one. `userdata`, not `Signal`, because a
---class in a union admits any table.
---@alias Bound userdata
"#;

    /// Each handle's methods, read off one instance (a userdata's `__index`, a table's function
    /// fields), match its stub classes' `Class:method` and `---@field name fun(` both ways. One
    /// `Signal` userdata backs the three signal classes.
    #[test]
    fn the_stubs_declare_every_handle_method() {
        let (_dir, loader) = engine_loader();
        let source = stubs();
        for (sample, classes) in [
            (r#"state("probe", 1)"#, &["Signal", "StateSignal", "ScrollSignal"][..]),
            ("timer(1000, function() end)", &["TimerHandle"]),
            (r#"process.run("true", {}, function() end, function() end)"#, &["ProcessHandle"]),
            (r#"palette.quantize("/probe.png", nil, function() end)"#, &["PaletteHandle"]),
            (r#"file.read("/probe", function() end)"#, &["FileHandle"]),
            (r#"session_process { name = "probe" }"#, &["SessionProcessHandle"]),
            (r#"persistent_table { path = "/probe" }"#, &["PersistentTable"]),
            ("mantle.audio", &["AudioCapability"]),
            ("mantle.idle", &["IdleCapability"]),
        ] {
            let declared: std::collections::BTreeSet<String> =
                classes.iter().flat_map(|class| stub_methods(&source, class)).collect();
            let methods = match loader.lua().load(sample).eval::<Value>().unwrap() {
                Value::UserData(handle) => match handle.metatable().unwrap().get::<Value>("__index").unwrap() {
                    Value::Table(methods) => methods,
                    // A function `__index` (a capability's actions, a state's `on_change` field) has no
                    // table to list: every declared name, and a capability's actions, must resolve.
                    _ => {
                        let actions = sample.strip_prefix("mantle.").map_or(Vec::new(), |name| {
                            capability::actions(shared::Capability::from_name(name).unwrap())
                                .iter()
                                .map(|a| a.to_string())
                                .collect()
                        });
                        let table = loader.lua().create_table().unwrap();
                        for name in actions.into_iter().chain(declared.iter().cloned()) {
                            table
                                .set(name.clone(), mlua::ObjectLike::get::<Value>(&handle, name).unwrap_or(Value::Nil))
                                .unwrap();
                        }
                        table
                    }
                },
                Value::Table(handle) => handle,
                other => panic!("`{sample}` gave {other:?}"),
            };
            let engine: std::collections::BTreeSet<String> = methods
                .pairs::<String, Value>()
                .map(Result::unwrap)
                .filter(|(_, v)| v.is_function())
                .map(|(k, _)| k)
                .collect();
            assert_eq!(engine, declared, "lua-meta's {classes:?} methods are out of step with `{sample}`");
        }
    }

    /// `class`'s declared methods and its parents'.
    fn stub_methods(source: &str, class: &str) -> std::collections::BTreeSet<String> {
        let (mut methods, mut current) = (std::collections::BTreeSet::new(), "");
        for line in source.lines() {
            if let Some(rest) = line.strip_prefix("---@class ") {
                let (name, parents) = rest.split_once(':').unwrap_or((rest, ""));
                current = name.split('<').next().unwrap_or(name);
                for parent in parents.split(',').filter(|_| current == class) {
                    methods.extend(stub_methods(source, parent.split('<').next().unwrap_or(parent).trim()));
                }
            } else if let Some((name, ty)) = line.strip_prefix("---@field ").and_then(|rest| rest.split_once(' '))
                && current == class
                && ty.starts_with("fun(")
            {
                methods.insert(name.to_string());
            } else if let Some((name, _)) =
                line.strip_prefix(&format!("function {class}:")).and_then(|r| r.split_once('('))
            {
                methods.insert(name.to_string());
            }
        }
        methods
    }

    /// Every `lua-meta` file, concatenated.
    fn stubs() -> String {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../lua-meta");
        std::fs::read_dir(dir).unwrap().map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap()).collect()
    }

    /// A loader with every engine global registered, as a start builds it.
    fn engine_loader() -> (tempfile::TempDir, Loader) {
        let dir = tempfile::tempdir().unwrap();
        let dirty = signal::DirtyFlag::new();
        let loader = Loader::new(dirty.clone(), dir.path()).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let commands = capability::CommandSender::new(0, tx);
        loader.register_registries(&commands, RegistryMode::Check).unwrap();
        namespace::build(&loader, &dirty, &commands, &dir.path().join("shell.lua")).unwrap();
        (dir, loader)
    }

    #[test]
    fn evaluate_accepts_every_root_role_in_one_top_level_array() {
        // ADR-0040 decision 1: root roles may be mixed. ADR-0052 decision 2: the compositor decides
        // when the lock surface exists; the loader only admits its declaration location.
        let loader = test_loader();
        let output = loader
            .evaluate(
                r##"return {
                    panel { id = "bar", layer = "top" },
                    window { id = "settings", title = "Settings" },
                    popup { id = "menu", parent = "bar", width = 200, height = 120, anchor_rect = { x = 0, y = 0, width = 86, height = 24 } },
                    lock { id = "screen", child = rect { background = "#000000FF" } },
                }"##,
            )
            .unwrap();
        let kinds: Vec<&str> = output.surfaces.iter().map(|s| s.kind).collect();
        assert_eq!(kinds, ["panel", "window", "popup", "lock"]);
    }

    #[test]
    fn to_lua_maps_null_to_a_falsy_nil_with_an_array_hole_and_leaves_non_null_fields_unchanged() {
        let loader = test_loader();

        /* Actual bug: mlua's default `serialize_none_to_null` maps JSON `null` to truthy
        lightuserdata, so a live Telegram tray item's `icon_path = null` made `if item.icon_path`
        assume a real path. Type checks still pass for that sentinel; only truthiness tells it from
        nil. Live tray nulls sit inside `items[1]`, so a fix handling only the outer value fails. */
        for (json, expr) in [
            (serde_json::json!({ "icon_path": null }), "payload.icon_path"),
            (
                serde_json::json!({ "items": [{ "icon_name": "org.telegram.desktop-mute-symbolic", "icon_path": null }] }),
                "payload.items[1].icon_path",
            ),
        ] {
            loader.lua().globals().set("payload", json::to_lua(loader.lua(), &json).unwrap()).unwrap();
            let result: String =
                loader.lua().load(format!(r#"if {expr} then return "truthy" else return "falsy" end"#)).eval().unwrap();
            assert_eq!(result, "falsy", "{expr}");
        }

        /* Trade-off: null-to-nil leaves an array hole; `ipairs` stops there, while `#` and direct
        indexing see past it. No capability payload has a null element today, only optional fields,
        but configs iterate capability lists with `ipairs`. */
        let json = serde_json::json!({ "xs": [1, null, 3] });
        let value = json::to_lua(loader.lua(), &json).unwrap();
        loader.lua().globals().set("state", value).unwrap();

        let ipairs_count: i64 =
            loader.lua().load("local n = 0 for _ in ipairs(state.xs) do n = n + 1 end return n").eval().unwrap();
        assert_eq!(ipairs_count, 1, "ipairs must stop at the hole the nil leaves");
        // Indexing reaches past the hole; this is a hole, not truncation.
        let third: i64 = loader.lua().load("return state.xs[3]").eval().unwrap();
        assert_eq!(third, 3);
    }
}
