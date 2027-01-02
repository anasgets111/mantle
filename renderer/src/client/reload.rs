//! One reload as a transaction: what the shell on screen registered is set aside while `shell.lua`
//! runs and its result is applied, then dropped, or put back when either fails. The set-aside half is
//! out of the new run's reach, so an old handle held in a global cannot cancel it. Evaluation and apply
//! share one turn, so no callback or frame sees the gap.

use mlua::Function;
use shared::error;

use super::RendererClient;
use crate::layout::node::SurfaceSpec;
use crate::lua::capability::CapabilityHandle;
use crate::lua::surfaces::{Saved, evaluate_and_specs};
use crate::lua::{self, LoadOutput, LoaderError};

/// What the evaluation under way replaces.
pub(super) struct Replaced {
    saved: Saved,
    /// Children under an older id are the shell on screen's.
    first_child: u64,
    pushed: Vec<(CapabilityHandle, Vec<Function>)>,
    states: lua::signal::StateHandlers,
    actions: lua::action::Actions,
    timers: lua::timer::Timers,
    focus: lua::focus::Queued,
    /// Window requests waiting, which a reload keeps.
    window_requests: usize,
    idle: lua::idle::Registered,
    palette: lua::palette::Pending,
    file: lua::file::Pending,
}

impl RendererClient {
    /// Runs `shell.lua` with every registry empty and what it sends out held. [`Self::commit_reload`] or
    /// [`Self::discard_pending`] ends what this opens; a failure here is rolled back already.
    pub(super) fn evaluate(&mut self) -> Result<(LoadOutput, Vec<SurfaceSpec>), LoaderError> {
        self.discard_pending();
        let lua = self.loader.lua();
        let saved = Saved::take(&self.loader)?;
        self.commands.hold();
        self.off_thread.file.hold();
        let handles = self.capabilities.values().chain([&self.rescue_handle, &self.screens_handle]);
        self.state.replaced = Some(Replaced {
            saved,
            first_child: self.commands.next_id(),
            pushed: handles.map(|handle| (handle.clone(), handle.set_aside())).collect(),
            states: lua::signal::set_aside_state_handlers(lua),
            actions: lua::action::set_aside(lua),
            timers: lua::timer::set_aside(lua),
            focus: lua::focus::set_aside(lua),
            window_requests: lua::toplevel::waiting(lua),
            idle: self.idle_registry.set_aside(),
            palette: self.off_thread.palette.set_aside(),
            file: self.off_thread.file.set_aside(),
        });
        lua::forget_raised();
        let evaluated = evaluate_and_specs(&self.loader, &self.shell_lua_path);
        if evaluated.is_err() {
            self.discard_pending();
        }
        evaluated
    }

    /// The evaluation is applied: ends the replaced one's children, then lets out what the new one sent.
    pub(super) fn commit_reload(&mut self) {
        let Some(replaced) = self.state.replaced.take() else { return };
        let commands = self.commands.release();
        let jobs = self.off_thread.file.release();
        // A timer a dying child's `on_exit` arms, such as a retry, would start a second child.
        let timers = lua::timer::set_aside(self.loader.lua());
        self.process_registry.kill_before(replaced.first_child);
        lua::timer::put_back(self.loader.lua(), timers);
        // Files first, as called at once they would be under way before a program that reads them starts.
        self.off_thread.file.start(jobs);
        self.commands.send_held(commands);
    }

    /// Drops an evaluation that raised, or that the apply or the caller refused, and puts back what it
    /// would have replaced. Call it before the rescue push, which a kept `mantle.rescue:on_change` hears.
    pub fn discard_pending(&mut self) {
        self.state.pending = None;
        let Some(replaced) = self.state.replaced.take() else { return };
        let lua = self.loader.lua();
        self.commands.drop_held();
        drop(self.off_thread.file.release());
        self.process_registry.forget_from(replaced.first_child);
        if let Err(err) = replaced.saved.restore(&self.loader) {
            error!("failed to put back the globals of the shell on screen: {err}");
        }
        for (handle, handlers) in replaced.pushed {
            handle.put_back(handlers);
        }
        lua::signal::put_back_state_handlers(lua, replaced.states);
        lua::action::put_back(lua, replaced.actions);
        lua::timer::put_back(lua, replaced.timers);
        lua::focus::put_back(lua, replaced.focus);
        lua::toplevel::drop_after(lua, replaced.window_requests);
        self.idle_registry.put_back(replaced.idle);
        self.off_thread.palette.put_back(replaced.palette);
        self.off_thread.file.put_back(replaced.file);
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use shared::{CallOutcome, IdleState, ProcessExited, ProcessOutputLine, RendererFrame, SupervisorFrame};
    use tokio::sync::mpsc::UnboundedReceiver;

    use super::super::tests::{client_for, push, reload, rescue_state, run_startup};
    use super::*;

    /// Every command queued since the last call, as `capability:action id`.
    fn sent(rx: &mut UnboundedReceiver<RendererFrame>) -> Vec<(String, u64)> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|frame| match frame {
                RendererFrame::Command(command) => {
                    Some((format!("{}:{}", command.params.capability, command.params.action), command.id))
                }
                _ => None,
            })
            .collect()
    }

    fn names(sent: &[(String, u64)]) -> Vec<&str> {
        sent.iter().map(|(name, _)| name.as_str()).collect()
    }

    fn line(client: &mut RendererClient, id: u64) {
        let output = ProcessOutputLine { id, stream: shared::ProcessStream::Stdout, line: "x".into() };
        let _ = client.handle_frame(SupervisorFrame::ProcessOutput(output));
    }

    /// What ran since the last call.
    fn heard(client: &RendererClient) -> String {
        client.lua().load("local all = table.concat(heard, ',') heard = {} return all").eval().unwrap()
    }

    /// One of each registration, each noting `tag` when it runs.
    fn config(tag: &str, rest: &str) -> String {
        format!(
            r#"heard = heard or {{}}
            local function note(what) return function() heard[#heard + 1] = "{tag} " .. what end end
            mode = "{tag}"
            local count = state("count", 0)
            action("who", function() return "{tag} " .. mode .. count:get() .. store.key:get() end)
            if old_interval then old_interval:cancel() end
            old_interval = interval(1000, note("interval"))
            if old_child then old_child:kill() end
            old_child = process.run("child", {{}}, note("line"), note("exit"))
            mantle.clock:on_change(note("clock"))
            count:on_change(note("count"))
            mantle.idle:register_threshold(30, note("idle"), note("resume"))
            mantle.folders:watch("/{tag}")
            store = persistent_table {{ path = "/store.json", defaults = {{ key = "{tag}" }} }}
            {rest}
            return panel {{ id = "bar", layer = "top", child = rect {{ width = width }} }}"#
        )
    }

    /// Runs one of everything the shell on screen registered, and says what answered.
    fn exercise(client: &mut RendererClient, child: u64, count: i64) -> (String, CallOutcome) {
        lua::timer::dispatch_due(client.lua(), Instant::now() + Duration::from_secs(10 * count as u64));
        line(client, child);
        push(client, "clock", 1, serde_json::json!({ "seconds": 1 }));
        client.lua().load(format!("state('count', 0):set({count})")).exec().unwrap();
        lua::signal::run_state_handlers(client.lua());
        client.idle_registry.dispatch_event(30, IdleState::Idled);
        (heard(client), lua::action::dispatch(client.lua(), "who", &[]))
    }

    /// A save that raises, one the scene refuses and one the caller vetoes each leave the shell on screen
    /// whole and tell the Supervisor nothing; the good save after them replaces everything once.
    #[test]
    fn a_failed_reload_leaves_every_registration_and_a_good_one_replaces_each_once() {
        let (_dir, path, mut client, mut rx) = client_for(&config("old", ""));
        assert!(run_startup(&mut client));
        let startup = sent(&mut rx);
        assert_eq!(names(&startup), ["process:run", "idle:register", "folders:watch", "storage:open"]);
        let old = startup[0].1;
        let all =
            |tag: &str| ["interval", "line", "clock", "count", "idle"].map(|what| format!("{tag} {what}")).join(",");
        let says = |what: &str| CallOutcome::Returned(serde_json::json!(what));

        let breaks = r#"count:set(99) extra = true process.detach("x") mantle.idle:inhibit("x")"#;
        let refused = r#"width = state("w", 1):map(function() error("no") end)"#;
        for (count, rest) in [(1, "error('raised')"), (2, refused), (3, "")] {
            std::fs::write(&path, config("broken", &format!("{breaks} {rest}"))).unwrap();
            if client.reevaluate() {
                assert!(sent(&mut rx).is_empty(), "nothing leaves before the apply");
                match rest {
                    "" => client.discard_pending(),
                    _ => assert!(!client.handle_apply_pending()),
                }
            }
            assert!(rest.is_empty() || rescue_state(&client.loader).0);
            assert!(client.lua().load("return extra == nil and width == nil").eval::<bool>().unwrap(), "{rest}");
            assert_eq!(exercise(&mut client, old, count), (all("old"), says(&format!("old old{count}old"))), "{rest}");
            assert!(sent(&mut rx).is_empty(), "the Supervisor heard of it: {rest}");
        }

        assert!(reload(&mut client, &path, &config("new", "")));
        let swapped = sent(&mut rx);
        assert_eq!(
            names(&swapped),
            [
                "process:kill",
                "folders:unwatch",
                "idle:forget_thresholds",
                // `old_child:kill()` at the new top level, held like the rest.
                "process:kill",
                "process:run",
                "idle:register",
                "folders:watch",
                "storage:open"
            ]
        );
        assert_eq!(swapped[0].1, old);
        line(&mut client, old);
        let _ = client.handle_frame(SupervisorFrame::ProcessExited(ProcessExited { id: old, code: Some(0) }));
        assert_eq!(heard(&client), "old exit", "its exit is heard once, and no line after the kill");
        assert_eq!(exercise(&mut client, swapped[4].1, 4), (all("new"), says("new new4new")));
    }

    /// Putting back a state the failed run never wrote is no write.
    #[test]
    fn a_save_that_raises_lays_out_again_only_for_a_state_it_changed() {
        let config = |rest: &str| {
            format!(
                r#"w = state("w", 5) {rest}
                return panel {{ id = "bar", layer = "top", child = rect {{ width = w, height = 1 }} }}"#
            )
        };
        let (_dir, path, mut client, _rx) = client_for(&config(""));
        assert!(run_startup(&mut client));
        while client.re_resolve_if_dirty() {}
        assert!(!reload(&mut client, &path, &config("error('no')")));
        assert!(!client.re_resolve_if_dirty());
        assert!(!reload(&mut client, &path, &config("w:set(9) error('no')")));
        assert!(client.re_resolve_if_dirty());
        assert_eq!(client.scene().surface("bar@TEST").unwrap().children[0].rect.width, 5.0);
    }

    /// The closures of the shell on screen hear the exit only once they are replaced. A retry it arms
    /// is dropped, and a top level that trusts a flag an exit clears starts nothing.
    #[test]
    fn an_applied_reload_ends_the_old_children_after_its_top_level() {
        let config = r#"
            seen = tostring(busy)
            if not busy then
                busy = true
                process.run("follow", {}, function() end, function(code)
                    busy, last = false, tostring(code)
                    timer(1, function() retried = true end)
                end)
            end
            return panel { id = "bar", layer = "top" }"#;
        let (_dir, path, mut client, mut rx) = client_for(config);
        assert!(run_startup(&mut client));
        assert_eq!(names(&sent(&mut rx)), ["process:run"]);
        assert!(reload(&mut client, &path, config));
        assert_eq!(names(&sent(&mut rx)), ["process:kill"], "the flag still said busy");
        lua::timer::dispatch_due(client.lua(), Instant::now() + Duration::from_secs(5));
        let got: (String, bool, String, Option<bool>) =
            client.lua().load("return seen, busy, last, retried").eval().unwrap();
        assert_eq!(got, ("true".into(), false, "nil".into(), None));
    }

    /// The pattern the docs give for a flag and a handle an exit clears: right when the new top level
    /// starts the program again and when a click started it.
    #[test]
    fn a_flag_an_exit_clears_is_right_after_a_reload_however_the_program_was_started() {
        let config = |rest: &str| {
            format!(
                r#"local recording = state("recording", false)
                function record()
                    recording:set(true)
                    local mine
                    mine = process.run("wf-recorder", {{}}, function() end, function()
                        if recorder ~= mine then return end
                        recorder = nil
                        recording:set(false)
                    end)
                    recorder = mine
                end
                {rest}
                return panel {{ id = "bar", layer = "top" }}"#
            )
        };
        let (_dir, path, mut client, mut rx) = client_for(&config("record()"));
        let on = |client: &RendererClient| {
            client.lua().load("return state('recording', false):get(), recorder ~= nil").eval::<(bool, bool)>().unwrap()
        };
        assert!(run_startup(&mut client));
        assert!(reload(&mut client, &path, &config("record()")));
        assert_eq!(on(&client), (true, true), "the new program runs");
        let id = sent(&mut rx).pop().unwrap().1;
        let _ = client.handle_frame(SupervisorFrame::ProcessExited(ProcessExited { id, code: Some(0) }));
        assert_eq!(on(&client), (false, false), "its own exit clears both");
        client.lua().load("record()").exec().unwrap();
        assert!(reload(&mut client, &path, &config("")));
        assert_eq!(on(&client), (false, false), "a click's program ended with the reload");
    }

    /// Window, field and scroll requests go straight from Lua to the Renderer, past the held commands. A
    /// refused apply also runs passes, which consume a scroll request and clamp an offset.
    #[test]
    fn a_failed_reload_keeps_only_what_the_shell_on_screen_asked_of_windows_fields_and_scrolls() {
        let config = |height: u32, rest: &str| {
            format!(
                r#"{rest}
                return {{
                    panel {{ id = "a", layer = "top", child = column {{ height = 100, scroll = scroll("list"),
                        children = {{ rect {{ width = 10, height = {height} }} }} }} }},
                    panel {{ id = "b", layer = "top", child = rect {{ width = width }} }},
                }}"#
            )
        };
        let ask = |what: &str, to: u32| {
            format!(
                "toplevel('{what}'):set_maximized(true) focus_target('{what}'):set_text('t') scroll('list'):scroll_to({to})"
            )
        };
        let (_dir, path, mut client, _rx) = client_for(&config(900, ""));
        assert!(run_startup(&mut client));
        let list = |client: &RendererClient| {
            lua::signal::from_userdata(&client.lua().load("return scroll('list')").eval().unwrap()).unwrap()
        };
        let refused = "width = state('w', 1):map(function() error('no') end)";
        for (round, rest) in ["error('raised')", refused, ""].into_iter().enumerate() {
            for waiting in [true, false] {
                client.lua().load(ask("old", 300 + round as u32)).exec().unwrap();
                if !waiting {
                    while client.re_resolve_if_dirty() {}
                    lua::toplevel::take_state_requests(client.lua());
                    lua::focus::take_texts(client.lua());
                }
                let (asked, offset) = (list(&client).pending_scroll(), list(&client).scroll_offset());
                assert_eq!(asked.is_some(), waiting);
                let broken = format!("{} scroll('other'):scroll_to(5) {rest}", ask("broken", 20));
                std::fs::write(&path, config(150, &broken)).unwrap();
                if client.reevaluate() {
                    match rest {
                        "" => client.discard_pending(),
                        _ => assert!(!client.handle_apply_pending()),
                    }
                }
                assert_eq!((list(&client).pending_scroll(), list(&client).scroll_offset()), (asked, offset), "{rest}");
                let other = client.lua().load("return scroll('other')").eval().unwrap();
                assert_eq!(lua::signal::from_userdata(&other).unwrap().pending_scroll(), None);
                let windows = lua::toplevel::take_state_requests(client.lua());
                assert_eq!(windows.iter().map(|asked| &*asked.window).collect::<Vec<_>>(), ["old"][..waiting as usize]);
                let fields = lua::focus::take_texts(client.lua());
                assert_eq!(fields.iter().map(|(name, _)| &**name).collect::<Vec<_>>(), ["old"][..waiting as usize]);
                while client.re_resolve_if_dirty() {}
                assert_eq!(list(&client).scroll_offset(), Some(300.0 + round as f32), "{rest}");
            }
        }
        assert!(reload(&mut client, &path, &config(900, &ask("new", 20))));
        while client.re_resolve_if_dirty() {}
        assert_eq!(list(&client).scroll_offset(), Some(20.0));
        assert_eq!(lua::toplevel::take_state_requests(client.lua()).len(), 1);
        assert_eq!(lua::focus::take_texts(client.lua()).len(), 1);
    }

    /// An old `on_exit` runs between the new top level's watch and its sending.
    #[test]
    fn a_folder_an_old_exit_unwatches_is_still_known_when_the_new_shell_watches_it() {
        let watch = "mantle.folders:watch('/a')";
        let run = "process.run('x', {}, print, function() mantle.folders:unwatch('/a') end)";
        let (_dir, path, mut client, mut rx) = client_for(&format!("{watch} {run} return {{}}"));
        assert!(run_startup(&mut client));
        assert!(reload(&mut client, &path, &format!("{watch} return {{}}")));
        assert_eq!(names(&sent(&mut rx)).last(), Some(&"folders:watch"));
        assert!(reload(&mut client, &path, "return {}"));
        assert_eq!(names(&sent(&mut rx)), ["folders:unwatch"]);
    }

    /// Nothing is on screen to fall back to, so a first evaluation that raises leaves nothing running.
    #[test]
    fn a_first_evaluation_that_raises_starts_nothing_and_a_capability_it_read_stays_started() {
        let (_dir, path, mut client, mut rx) = client_for(&config("broken", "local _ = mantle.audio error('no')"));
        assert!(!run_startup(&mut client));
        let mut started = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            let RendererFrame::StartCapability { capability } = frame else { panic!("{frame:?} left a failed start") };
            started.push(capability.as_str());
        }
        assert_eq!(started, ["clock", "idle", "folders", "storage", "audio"]);
        assert!(lua::timer::next_deadline(client.lua()).is_none());
        assert!(reload(&mut client, &path, &config("new", "")));
        assert_eq!(names(&sent(&mut rx)), ["process:run", "idle:register", "folders:watch", "storage:open"]);
    }

    /// A write is an outside effect like a command; a read the shell on screen has under way still answers.
    #[test]
    fn a_failed_reload_writes_no_file_and_keeps_a_read_under_way() {
        let (dir, path, mut client, _rx) = client_for("return {}");
        // The client's own registry is the dry one of a check.
        let file = lua::file::FileRegistry::new(None);
        lua::file::register(client.lua(), file.clone()).unwrap();
        client.off_thread.file = file;
        let (input, out) = (dir.path().join("in"), dir.path().join("out"));
        std::fs::write(&input, "text").unwrap();
        let broken = dir.path().join("broken");
        let shell = |tag: &str, rest: &str| {
            let out = if tag == "broken" { &broken } else { &out };
            format!("file.write({out:?}, {tag:?}, nil, function() wrote = {tag:?} end) {rest} return {{}}")
        };
        std::fs::write(&path, shell("old", &format!("file.read({input:?}, function(t) read = t end) palette.quantize('/none', nil, function() tinted = true end)"))).unwrap();
        assert!(run_startup(&mut client));
        assert!(!reload(&mut client, &path, &shell("broken", "error('no')")));
        let until = |client: &RendererClient, done: &str| {
            lua::calls::poll_until(|| client.poll_off_thread(), || client.lua().load(done).eval().unwrap());
        };
        until(&client, "return read == 'text' and wrote == 'old' and tinted");
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "old");
        assert!(reload(&mut client, &path, &shell("new", "")));
        until(&client, "return wrote == 'new'");
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "new");
        assert!(!broken.exists(), "the one writer would have reached it before the new write");
    }
}
