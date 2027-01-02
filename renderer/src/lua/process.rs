//! `process` global table and `ProcessHandle` userdata (ADR-0026).
//!
//! `process.run(cmd, args, on_line, on_exit)` runs on the Wayland dispatch thread during Lua
//! evaluation, with no socket in scope. [`ProcessRegistry`] queues the outbound `"process"`/`"run"`
//! envelope through the generation's [`CommandSender`] (ADR-0039).
//!
//! `Rc<RefCell<_>>` is correct because the registry and Lua closures stay on that thread.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use mlua::{Function, Lua, Table, Value};
use shared::{ProcessStream, info};

use super::luacats::{As, lua_class, lua_fn, spelled, union};

use super::capability::CommandSender;
use crate::lua::call_logged;

/// One `process.run` callback pair, retained until matching `SupervisorFrame::ProcessExited`.
struct PendingProcess {
    on_line: Function,
    on_exit: Function,
    /// The program and arguments, when `shell.lua` started it as it loaded.
    top_level: Option<(String, Vec<String>)>,
}

/// Retains callbacks, assigns `CommandEnvelope.id` in the Renderer (ADR-0026), and queues
/// outbound `"process"` commands. Renderer assignment permits synchronous `ProcessHandle` return.
#[derive(Clone)]
pub struct ProcessRegistry {
    pending: Rc<RefCell<BTreeMap<u64, PendingProcess>>>,
    commands: CommandSender,
}

impl ProcessRegistry {
    pub fn new(commands: CommandSender) -> Self {
        ProcessRegistry { pending: Rc::default(), commands }
    }

    /// `process.capture`: the Supervisor answers a `"capture"` with at most one stdout frame carrying
    /// the whole text, so the callbacks are plain `run` ones: the line is stashed, `on_exit` delivers it.
    fn capture(&self, lua: &Lua, cmd: &str, args: &[String], on_done: Function) -> mlua::Result<ProcessHandle> {
        let stdout = Rc::new(RefCell::new(String::new()));
        let stash = stdout.clone();
        let on_line = lua.create_function(move |_, (text, _stream): (String, String)| {
            *stash.borrow_mut() = text;
            Ok(())
        })?;
        // A killed or unspawned child has nothing worth handing over: stdout is `nil` with the code.
        let on_exit = lua.create_function(move |_, code: Option<i32>| {
            on_done.call::<()>((code.map(|_| std::mem::take(&mut *stdout.borrow_mut())), code))
        })?;
        Ok(self.start("capture", cmd, args, on_line, on_exit))
    }

    fn start(&self, action: &str, cmd: &str, args: &[String], on_line: Function, on_exit: Function) -> ProcessHandle {
        let id = self.commands.next_id();
        let top_level = self.commands.holding().then(|| (cmd.to_string(), args.to_vec()));
        self.pending.borrow_mut().insert(id, PendingProcess { on_line, on_exit, top_level });
        self.commands.send_as(id, "process", action, vec![serde_json::json!(cmd), serde_json::json!(args)]);
        ProcessHandle { id, registry: self.clone() }
    }

    /// Queues a `"detach"` with no callbacks retained: a detached program has no handle, no
    /// output and no exit code to deliver, so there is no pending pair to leak (ADR-0188). The
    /// envelope still carries an id because every command does; nothing ever answers it.
    fn detach(&self, cmd: &str, args: &[String], opts: Option<serde_json::Value>) {
        let mut arguments = vec![serde_json::json!(cmd), serde_json::json!(args)];
        arguments.extend(opts);
        self.commands.send("process", "detach", arguments);
    }

    fn kill(&self, id: u64) {
        self.commands.send_as(id, "process", "kill", Vec::new());
    }

    /// Kills every child with an id below `first` and runs each `on_exit(nil)` now, in start order,
    /// when a reload is applied. Not before its top level runs: that may still fail, and the closures of
    /// the shell on screen would then take a living child for a dead one.
    /// Forgetting the ids drops the output still in flight and the Supervisor's later exit frames.
    /// One pass: a child an `on_exit` starts here outlives this reload, so a retry chain cannot spin.
    pub fn kill_before(&self, first: u64) {
        for cmd in self.not_started_again(first) {
            info!("the reload ended {cmd}: the new shell.lua did not start it again with the same arguments");
        }
        let ids: Vec<u64> = self.pending.borrow().range(..first).map(|(id, _)| *id).collect();
        for id in ids {
            self.kill(id);
            self.dispatch_exit(id, None);
        }
    }

    /// Programs the replaced top level started, under an id below `first`, that the new one did not.
    fn not_started_again(&self, first: u64) -> Vec<String> {
        let pending = self.pending.borrow();
        let new: Vec<_> = pending.range(first..).filter_map(|(_, child)| child.top_level.as_ref()).collect();
        let old = pending.range(..first).filter_map(|(_, child)| child.top_level.as_ref());
        old.filter(|started| !new.contains(started)).map(|(cmd, _)| cmd.clone()).collect()
    }

    /// Forgets the children of a failed evaluation, whose starts were held and never sent.
    pub fn forget_from(&self, first: u64) {
        self.pending.borrow_mut().split_off(&first);
    }

    /// Dispatches `SupervisorFrame::ProcessOutput` to `id`'s `on_line`. Stale/unknown ids, including
    /// forgotten generations or wire desyncs, are ignored.
    pub fn dispatch_output(&self, id: u64, stream: ProcessStream, line: String) {
        let on_line = self.pending.borrow().get(&id).map(|p| p.on_line.clone());
        let Some(on_line) = on_line else { return };
        call_logged(&on_line, (line, stream_name(stream)), format_args!("process.run(id={id}): on_line"));
    }

    /// Dispatches `SupervisorFrame::ProcessExited`, invokes `on_exit`, then forgets the id
    /// (ADR-0026).
    pub fn dispatch_exit(&self, id: u64, code: Option<i32>) {
        let on_exit = self.pending.borrow_mut().remove(&id).map(|p| p.on_exit);
        let Some(on_exit) = on_exit else { return };
        call_logged(&on_exit, code, format_args!("process.run(id={id}): on_exit"));
    }
}

spelled!(ProcessStream => union(&[ProcessStream::Stdout, ProcessStream::Stderr].map(stream_name)));

/// Which pipe an `on_line` line came from.
fn stream_name(stream: ProcessStream) -> &'static str {
    match stream {
        ProcessStream::Stdout => "stdout",
        ProcessStream::Stderr => "stderr",
    }
}

/// Opaque userdata returned to Lua.
pub struct ProcessHandle {
    id: u64,
    registry: ProcessRegistry,
}

lua_class! {
    impl ProcessHandle {
        /// `SIGTERM` to its process group, `SIGKILL` 100 ms later; `on_exit` still fires. A no-op after exit.
        fn kill(_lua, this) {
            this.registry.kill(this.id);
            Ok(())
        }
    }
}

/// The `opts` table of `process.detach`, checked as `shared::action::LaunchOpts`.
struct DetachOpts;
spelled!(DetachOpts => r#"{ env?: table<string, string|false>, [string]: "no such property" }"#);

/// Registers `process.run(cmd, args, on_line, on_exit)` and `process.detach(cmd, args, opts)`; mlua's
/// closure signature supplies argument validation.
pub fn register(lua: &Lua, registry: ProcessRegistry) -> mlua::Result<()> {
    let detach_registry = registry.clone();
    let capture_registry = registry.clone();
    super::luacats::lua_table!(lua, process)?;
    lua_fn!(
        lua,
        /// Spawns `cmd` with stdout and stderr piped and stdin on `/dev/null`, without blocking (ADR-0026).
        /// Called while `shell.lua` loads, it starts once the config is applied.
        /// The process belongs to the evaluation: a reload kills its group and calls `on_exit(nil)`.
        /// Callbacks run unbudgeted; a raise is logged as a warning.
        /// [docs](https://anasgets111.github.io/mantle/guide/processes.html#processrun)
        fn process.run(
            lua,
            /// Looked up on `PATH`; no shell, so no globbing, pipes or quoting.
            cmd: String,
            /// Already split: `"a b"` is one argument. `nil` is none; a hole or a named key raises.
            args: Option<As<Table, Vec<String>>>,
            /// Once per line, newline stripped, cut at 64 KiB. Accumulate here and decode in `on_exit`.
            on_line: fn(line: String, stream: ProcessStream),
            /// `nil` when a signal ended it or it failed to spawn.
            on_exit: fn(code: Option<i32>),
        ) -> ProcessHandle {
            Ok(registry.start("run", &cmd, &arg_list(lua, "process.run", args)?, on_line, on_exit))
        }
    )?;
    lua_fn!(
        lua,
        /// Runs `cmd` like `process.run`, then hands `on_done` its whole stdout as one string, newlines
        /// kept, and its exit code. stderr is dropped. Only the first 1 MiB of stdout is kept.
        /// A reload kills it and calls `on_done(nil, nil)`.
        /// [docs](https://anasgets111.github.io/mantle/guide/processes.html#processcapture)
        fn process.capture(
            lua,
            /// Looked up on `PATH`; no shell, so no globbing, pipes or quoting.
            cmd: String,
            /// Already split: `"a b"` is one argument. `nil` is none; a hole or a named key raises.
            args: Option<As<Table, Vec<String>>>,
            /// `stdout` and `code` are both `nil` when a signal ended it or it failed to spawn.
            on_done: fn(stdout: Option<String>, code: Option<i32>),
        ) -> ProcessHandle {
            capture_registry.capture(lua, &cmd, &arg_list(lua, "process.capture", args)?, on_done)
        }
    )?;
    lua_fn!(
        lua,
        /// Spawns `cmd` in its own session with stdio on `/dev/null`; it outlives every reload and the
        /// shell. No handle, output or exit code, and a spawn failure is only logged (ADR-0188).
        /// `opts.env` sets variables (a string) or unsets them (`false`) on top of the shell's environment.
        /// [docs](https://anasgets111.github.io/mantle/guide/processes.html#processdetach)
        fn process.detach(
            lua,
            /// Looked up on `PATH`; no shell, so no globbing, pipes or quoting.
            cmd: String,
            /// Already split: `"a b"` is one argument. `nil` is none; a hole or a named key raises.
            args: Option<As<Table, Vec<String>>>,
            /// `{ env = { NAME = "value", OTHER = false } }`. A bad name or value raises.
            opts: Option<As<Value, DetachOpts>>,
        ) {
            let opts = opts
                .map(|opts| super::json::to_json(lua, opts.0, Default::default()))
                .transpose()
                .and_then(|json| {
                    serde_json::from_value::<Option<shared::action::LaunchOpts>>(json.clone().unwrap_or_default())
                        .map(|_| json)
                        .map_err(|err| err.to_string())
                })
                .map_err(|err| mlua::Error::runtime(format!("process.detach: opts: {err}")))?;
            detach_registry.detach(&cmd, &arg_list(lua, "process.detach", args)?, opts);
            Ok(())
        }
    )
}

/// `args` read by every key: mlua's `Vec` stops at the first `nil` and would drop the rest unseen.
pub(super) fn arg_list(lua: &Lua, name: &str, args: Option<As<Table, Vec<String>>>) -> mlua::Result<Vec<String>> {
    let Some(args) = args else { return Ok(Vec::new()) };
    let entries =
        super::marshal::list_entries(&args.0).map_err(|why| mlua::Error::runtime(format!("{name}: args: {why}")))?;
    (1..)
        .zip(entries)
        .map(|(index, entry)| match entry {
            Value::Nil => Err(mlua::Error::runtime(format!("{name}: args[{index}] is nil"))),
            entry => lua.unpack(entry).map_err(|err| mlua::Error::runtime(format!("{name}: args[{index}]: {err}"))),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use shared::RendererFrame;
    use tokio::sync::mpsc;

    use super::*;
    use crate::lua::capability::tests::queued_command;

    fn lua_with_process(generation_id: u32) -> (Lua, ProcessRegistry, mpsc::UnboundedReceiver<RendererFrame>) {
        let lua = Lua::new();
        let (tx, rx) = mpsc::unbounded_channel();
        let registry = ProcessRegistry::new(CommandSender::new(generation_id, tx));
        register(&lua, registry.clone()).unwrap();
        (lua, registry, rx)
    }

    #[test]
    fn process_run_queues_a_well_formed_run_command_with_distinct_ids_and_its_handle_kills_under_the_same_id() {
        let (lua, _registry, mut rx) = lua_with_process(4);

        lua.load(r#"handle = process.run("echo", {"hi"}, function() end, function() end)"#).exec().unwrap();

        let envelope = queued_command(&mut rx).expect("a run command must have been queued");
        assert_eq!(envelope.params.generation_id, 4);
        assert_eq!(envelope.params.capability, "process");
        assert_eq!(envelope.params.action, "run");
        assert_eq!(envelope.params.arguments, vec![serde_json::json!("echo"), serde_json::json!(["hi"])]);
        assert_eq!(envelope.id, 0, "the first process.run call on a fresh registry gets id 0");

        // Ids are distinct and monotonic per call.
        lua.load(r#"process.run("b", nil, function() end, function() end)"#).exec().unwrap();
        let nil_args = queued_command(&mut rx).unwrap();
        assert_eq!(nil_args.id, 1);
        assert_eq!(nil_args.params.arguments, vec![serde_json::json!("b"), serde_json::json!([])], "nil args is none");

        lua.load(r#"handle = process.run("sleep", {"5"}, function() end, function() end); handle:kill()"#)
            .exec()
            .unwrap();

        let run_envelope = queued_command(&mut rx).unwrap();
        assert_eq!(run_envelope.id, 2);
        let kill_envelope = queued_command(&mut rx).expect("a kill command must have been queued");
        assert_eq!(kill_envelope.params.capability, "process");
        assert_eq!(kill_envelope.params.action, "kill");
        assert_eq!(kill_envelope.params.arguments, Vec::<serde_json::Value>::new());
        assert_eq!(kill_envelope.id, run_envelope.id);
    }

    #[test]
    fn process_detach_queues_a_command_and_retains_no_callbacks() {
        let (lua, registry, mut rx) = lua_with_process(7);

        let returned: mlua::Value = lua.load(r#"return process.detach("kate", {"notes.md"})"#).eval().unwrap();
        assert!(returned.is_nil(), "a detached program has no handle to give back");

        let envelope = queued_command(&mut rx).expect("a detach command must have been queued");
        assert_eq!(envelope.params.capability, "process");
        assert_eq!(envelope.params.action, "detach");
        assert_eq!(envelope.params.generation_id, 7);
        assert_eq!(envelope.params.arguments, vec![serde_json::json!("kate"), serde_json::json!(["notes.md"])]);
        assert!(
            registry.pending.borrow().is_empty(),
            "nothing may be retained for a process that will never report an exit"
        );

        lua.load(r#"process.detach("kate", nil, { env = { A = "1", B = false } })"#).exec().unwrap();
        let with_env = queued_command(&mut rx).unwrap();
        assert_eq!(with_env.params.arguments[2], serde_json::json!({"env": {"A": "1", "B": false}}));
        let err = lua.load(r#"process.detach("kate", nil, { env = { A = true } })"#).exec().unwrap_err();
        assert!(err.to_string().contains("process.detach: opts"), "{err}");
        assert!(queued_command(&mut rx).is_none(), "a refused env must not reach the Supervisor");
        let err = lua
            .load("local t = { 'x' } for _ = 1, 40 do t = { t, t } end process.detach('kate', nil, { env = t })")
            .exec()
            .unwrap_err();
        assert!(err.to_string().contains("values"), "{err}");

        lua.load(r#"process.detach("kate")"#).exec().unwrap();
        let bare = queued_command(&mut rx).unwrap();
        assert_eq!(bare.params.arguments, vec![serde_json::json!("kate"), serde_json::json!([])], "args are optional");
    }

    /// Reads the global a callback updated; callbacks have no other observable side channel.
    fn probe_table(lua: &Lua) -> mlua::Table {
        lua.load("probe = probe or {}; return probe").eval().unwrap()
    }

    #[test]
    fn dispatch_output_invokes_the_registered_on_line_with_line_and_stream() {
        let (lua, registry, _rx) = lua_with_process(0);
        lua.load(r#"process.run("cmd", {}, function(line, stream) probe = { line = line, stream = stream } end, function() end)"#)
            .exec()
            .unwrap();

        registry.dispatch_output(0, ProcessStream::Stdout, "hello".to_string());

        let probe = probe_table(&lua);
        assert_eq!(probe.get::<String>("line").unwrap(), "hello");
        assert_eq!(probe.get::<String>("stream").unwrap(), "stdout");

        registry.dispatch_output(0, ProcessStream::Stderr, "oops".to_string());
        let probe = probe_table(&lua);
        assert_eq!(probe.get::<String>("stream").unwrap(), "stderr");
    }

    #[test]
    fn dispatch_exit_passes_the_code_or_nil_then_forgets_the_id() {
        let (lua, registry, _rx) = lua_with_process(0);
        lua.load(r#"process.run("cmd", {}, function() end, function(code) probe = { code = code } end)"#)
            .exec()
            .unwrap();

        registry.dispatch_exit(0, Some(3));
        let probe = probe_table(&lua);
        assert_eq!(probe.get::<i64>("code").unwrap(), 3);

        lua.load("probe = nil").exec().unwrap();
        registry.dispatch_exit(0, Some(99));
        let is_nil: bool = lua.load("return probe == nil").eval().unwrap();
        assert!(is_nil, "a second dispatch_exit for an already-dispatched id must be a no-op");

        lua.load(r#"process.run("cmd", {}, function() end, function(code) probe = { is_nil = code == nil } end)"#)
            .exec()
            .unwrap();
        registry.dispatch_exit(1, None);
        assert!(
            probe_table(&lua).get::<bool>("is_nil").unwrap(),
            "a killed-by-signal exit must pass nil, not a synthesized code"
        );
    }

    #[test]
    fn capture_queues_a_capture_and_delivers_the_whole_stdout_with_the_code_or_nils() {
        let (lua, registry, mut rx) = lua_with_process(2);
        lua.load(r#"process.capture("cmd", nil, function(out, code) probe = { out = out, code = code } end)"#)
            .exec()
            .unwrap();
        assert_eq!(queued_command(&mut rx).expect("queued").params.action, "capture");

        registry.dispatch_output(0, ProcessStream::Stdout, "a\nb\n".to_string());
        registry.dispatch_exit(0, Some(3));
        let probe = probe_table(&lua);
        assert_eq!((probe.get::<String>("out").unwrap(), probe.get::<i64>("code").unwrap()), ("a\nb\n".into(), 3));

        lua.load("probe = nil").exec().unwrap();
        lua.load(r#"process.capture("cmd", nil, function(out, code) probe = { n = out == nil and code == nil } end)"#)
            .exec()
            .unwrap();
        registry.dispatch_output(1, ProcessStream::Stdout, "partial".to_string());
        registry.kill_before(2);
        assert!(probe_table(&lua).get::<bool>("n").unwrap(), "a killed capture hands over nil, nil");

        lua.load(r#"process.capture("cmd", nil, function(out, code) probe = { out = out } end)"#).exec().unwrap();
        registry.dispatch_exit(2, Some(0));
        assert_eq!(probe_table(&lua).get::<String>("out").unwrap(), "", "no output is an empty string");
    }

    /// Only what `shell.lua` started as it loaded, which a click's program is not.
    #[test]
    fn a_reload_names_the_top_level_programs_the_new_one_did_not_start_again() {
        let (lua, registry, _rx) = lua_with_process(0);
        let run = |calls: &str| {
            lua.load(format!("local function r(c, a) process.run(c, a, print, print) end {calls}")).exec().unwrap()
        };
        run("r('click')");
        registry.commands.hold();
        run("r('kept', { 'a' }) r('edited', { 'a' }) r('removed')");
        registry.commands.release();
        registry.commands.hold();
        run("r('edited', { 'b' }) r('kept', { 'a' }) r('new')");
        assert_eq!(registry.not_started_again(4), ["edited", "removed"]);
        assert!(registry.not_started_again(0).is_empty());
    }

    #[test]
    fn a_hole_or_named_key_in_args_raises_instead_of_dropping_the_rest() {
        let (lua, _registry, mut rx) = lua_with_process(1);
        for (call, why) in [
            (r#"process.run("a", { "x", nil, "y" }, function() end, function() end)"#, "process.run: args[2] is nil"),
            (r#"process.capture("a", { "x", nil, "y" }, function() end)"#, "process.capture: args[2] is nil"),
            (r#"process.detach("a", { "x", flag = "y" })"#, "process.detach: args: key `flag` is not a list index"),
        ] {
            let err = lua.load(call).exec().unwrap_err().to_string();
            assert!(err.contains(why), "{call}: {err}");
        }
        assert!(queued_command(&mut rx).is_none(), "nothing runs with a shortened argv");
        lua.load(r#"process.run("a", { "x", 2 }, function() end, function() end)"#).exec().unwrap();
        let sent = queued_command(&mut rx).unwrap().params.arguments;
        assert_eq!(sent[1], serde_json::json!(["x", "2"]), "a number still coerces as before");
    }
}
