//! `s:on_change(fn(current, previous))` on named `state` and on a `:map` or `computed`. A write
//! only queues the change, and a derived signal is read again only in the drain, which runs before
//! the next layout pass, so no handler runs inside its writer's stack or a map's body.

use mlua::{AnyUserData, Function, Lua, Value};
use rustc_hash::FxHashMap;
use shared::error;

use super::{CellId, CpuBudget, FUNCTION_SLOT, Signal, SignalKind, same_value, tracking};
use crate::lua::location::{Site, report_raised};
use crate::lua::warn_raised;

/// Rounds per [`run`] (ADR-0288). A handler's write queues the next round, so a chain takes one
/// round per link; eight is deeper than a hand-written chain, and a loop stops after eight rounds
/// of handler budgets instead of hanging the turn.
const MAX_ROUNDS: usize = 8;

/// Handlers by state cell, and the writes since the last [`run`]: each written cell once, with
/// the value it held before its first write.
#[derive(Default)]
pub struct StateHandlers {
    handlers: FxHashMap<CellId, Vec<Function>>,
    pending: Vec<(CellId, Signal, Value)>,
    derived: Vec<Watched>,
}

/// A change [`run`] calls handlers for: their label, the handlers, `current` and `previous`.
type Change = (String, Vec<Function>, Value, Value);

/// A `:map` or `computed` with handlers. Held strongly: the computed registry is weak, and a
/// collected computed's [`tracking`] entry goes with it, leaving nothing to say it was written.
struct Watched {
    signal: AnyUserData,
    cell: CellId,
    name: String,
    /// The write clock after the last read; `None` when the next drain must read again: after a raise,
    /// or when [`take`] found it written since.
    stamp: Option<u64>,
    /// `None` until a read succeeds; the first success is the baseline and fires nothing.
    last: Option<Value>,
    handlers: Vec<Function>,
}

impl Watched {
    fn new(lua: &Lua, signal: AnyUserData, cell: CellId, site: Option<Site>, handler: Function) -> Self {
        let name = site.map_or_else(|| "a derived signal".to_string(), |site| format!("the signal created at {site}"));
        let mut watched = Self { signal, cell, name, stamp: None, last: None, handlers: vec![handler] };
        watched.last = watched.read(lua).map_err(|err| watched.report(&err)).ok();
        watched
    }

    fn read(&mut self, lua: &Lua) -> mlua::Result<Value> {
        let value = super::read(lua, &self.signal);
        // After the read, which stamps the signal's own cell when its value changed.
        self.stamp = value.is_ok().then(|| tracking::write_clock(lua));
        value
    }

    /// Logs a raise from [`Self::read`]; [`report_raised`] folds repeats.
    fn report(&self, err: &mlua::Error) {
        if let Ok(func) = self.signal.nth_user_value::<Function>(FUNCTION_SLOT) {
            report_raised(&func, format!("{}, read for on_change,", self.name), err);
        }
    }
}

/// `s:on_change(f)` on a state or, reading its baseline and firing nothing, a `:map` or `computed`.
/// ponytail: none can be removed, so a call inside a callback adds one per run until [`take`];
/// upgrade path: skip a handler already registered.
pub(super) fn add(lua: &Lua, signal: &AnyUserData, handler: Function) -> mlua::Result<()> {
    let (cell, site) = match &signal.borrow::<Signal>()?.0 {
        SignalKind::State { id, .. } => {
            crate::lua::app_data_or_default::<StateHandlers>(lua).handlers.entry(*id).or_default().push(handler);
            return Ok(());
        }
        SignalKind::Computed { out, site, .. } => (out.cell, *site),
        _ => return Ok(()),
    };
    if let Some(watched) =
        crate::lua::app_data_or_default::<StateHandlers>(lua).derived.iter_mut().find(|watched| watched.cell == cell)
    {
        watched.handlers.push(handler);
        return Ok(());
    }
    let watched = Watched::new(lua, signal.clone(), cell, site, handler);
    crate::lua::app_data_or_default::<StateHandlers>(lua).derived.push(watched);
    Ok(())
}

/// One round's changes: each queued state whose value differs from before its first write, read at
/// its turn so it sees an earlier handler's write to it, then the watched signals that changed.
fn changes(lua: &Lua, unread: impl FnMut(&Watched, mlua::Error)) -> impl Iterator<Item = Change> {
    let pending = lua.app_data_mut::<StateHandlers>().map(|mut registry| std::mem::take(&mut registry.pending));
    let derived = changed_derived(lua, unread);
    let states = pending.unwrap_or_default().into_iter().filter_map(|(id, signal, previous)| {
        // An earlier handler's write to it is in the value read here, so it owes no turn of its own.
        lua.app_data_mut::<StateHandlers>()?.pending.retain(|(queued, ..)| *queued != id);
        let current = signal.get_value(lua).ok().filter(|current| !same_value(current, &previous))?;
        let handlers = lua.app_data_ref::<StateHandlers>()?.handlers.get(&id)?.clone();
        Some((format!("state({:?})", super::globals::state_name(lua, id)), handlers, current, previous))
    });
    states.chain(derived)
}

/// Reads each watched signal again whose cell was written since its last read, and returns those
/// whose value differs from the last, adopting the new value as the baseline. One that raises goes
/// to `unread`.
fn changed_derived(lua: &Lua, mut unread: impl FnMut(&Watched, mlua::Error)) -> Vec<Change> {
    // Taken out: a read runs Lua, which may register another watcher.
    let Some(mut watched) =
        lua.app_data_mut::<StateHandlers>().map(|mut registry| std::mem::take(&mut registry.derived))
    else {
        return Vec::new();
    };
    let mut changed = Vec::new();
    for watched in &mut watched {
        if watched.stamp.is_some_and(|stamp| !tracking::written_since(stamp, &[watched.cell])) {
            continue;
        }
        let current = match watched.read(lua) {
            Ok(current) => current,
            Err(err) => {
                unread(watched, err);
                continue;
            }
        };
        if let Some(previous) = watched.last.replace(current.clone()).filter(|previous| !same_value(&current, previous))
        {
            changed.push((watched.name.clone(), watched.handlers.clone(), current, previous));
        }
    }
    let mut registry = crate::lua::app_data_or_default::<StateHandlers>(lua);
    watched.append(&mut registry.derived);
    registry.derived = watched;
    changed
}

/// Queues `signal`'s write for [`run`] when it has a handler. A cell already queued keeps its
/// first previous value, so `run` compares against what the handlers last saw.
pub(super) fn note_write(lua: &Lua, signal: &Signal, previous: Value) {
    let Some(id) = signal.cell_id() else { return };
    let Some(mut registry) = lua.app_data_mut::<StateHandlers>() else { return };
    if registry.handlers.contains_key(&id) && !registry.pending.iter().any(|(queued, ..)| *queued == id) {
        registry.pending.push((id, signal.clone(), previous));
    }
}

/// Runs the handlers of every state written since the last call whose value differs from before
/// its first write, and of every watched derived signal whose value differs from the last read,
/// each under its own CPU budget. A raising handler is logged; the value stays. Called once per
/// turn before the layout pass, like a capability push's `on_change`.
pub fn run(lua: &Lua) {
    let settle = |handler: &Function, outcome, name: &str| {
        warn_raised(handler, outcome, format_args!("{name}:on_change handler"));
        Ok(())
    };
    let _ = drain(lua, settle, |watched, err| watched.report(&err));
}

/// [`run`] for `mantle check`, which fails on the first raise, a watched signal's own included,
/// rather than log it.
pub(crate) fn check(lua: &Lua) -> mlua::Result<()> {
    let mut first = None;
    drain(lua, |_, outcome, _| outcome, |_, err| _ = first.get_or_insert(err))?;
    first.map_or(Ok(()), Err)
}

/// Runs the changes round by round, handing each handler's outcome to `settle`, whose error ends
/// it, and each watched signal that raised to `unread`.
fn drain(
    lua: &Lua,
    settle: impl Fn(&Function, mlua::Result<()>, &str) -> mlua::Result<()>,
    mut unread: impl FnMut(&Watched, mlua::Error),
) -> mlua::Result<()> {
    for _ in 0..MAX_ROUNDS {
        let mut round = changes(lua, &mut unread).peekable();
        if round.peek().is_none() {
            return Ok(());
        }
        for (name, handlers, current, previous) in round {
            for handler in handlers {
                settle(&handler, CpuBudget::call(lua, &handler, (current.clone(), previous.clone())), &name)?;
            }
        }
    }
    // A change left at the cap is dropped: a state's queue empties, a derived adopts its value.
    let left: Vec<String> = changes(lua, &mut unread).map(|(name, ..)| name).collect();
    if !left.is_empty() {
        error!(
            "on_change handlers were still changing signals after {MAX_ROUNDS} rounds, so the changes to {} run no handler; one handler's write probably undoes another's",
            left.join(", ")
        );
    }
    Ok(())
}

/// Takes the handlers and their queued writes out before each evaluation, which registers its own,
/// and after a failed one, whose own are dropped before [`restore`].
pub fn take(lua: &Lua) -> StateHandlers {
    let mut taken = std::mem::take(&mut *crate::lua::app_data_or_default::<StateHandlers>(lua));
    // Told apart now: an evaluation counts as writing every cell.
    for watched in &mut taken.derived {
        watched.stamp = watched.stamp.filter(|stamp| !tracking::written_since(*stamp, &[watched.cell]));
    }
    taken
}

/// Puts back what [`take`] took before an evaluation that failed. A derived signal unwritten until
/// then is read here, so the evaluation itself is no change to it.
pub fn restore(lua: &Lua, mut taken: StateHandlers) {
    for watched in taken.derived.iter_mut().filter(|watched| watched.stamp.is_some()) {
        // A raise clears the stamp, so the next drain reads again and logs it.
        let _ = watched.read(lua);
    }
    *crate::lua::app_data_or_default::<StateHandlers>(lua) = taken;
}

#[cfg(test)]
mod tests {
    use mlua::Lua;

    use super::super::tests::lua_with_state;
    use super::super::{promote_states, write_state};
    use super::*;

    fn count(lua: &Lua, name: &str) -> i64 {
        lua.globals().get::<i64>(name).unwrap()
    }

    #[test]
    fn a_lua_write_runs_the_handler_after_it_with_the_current_and_previous_value() {
        let (lua, _dirty) = lua_with_state();
        lua.load(
            r#"
            s = state("count", 1)
            seen = {}
            s:on_change(function(now, before) seen[#seen + 1] = before .. "->" .. now .. "@" .. s:get() end)
            s:set(2)
            during = #seen
            "#,
        )
        .exec()
        .unwrap();
        assert_eq!(count(&lua, "during"), 0, "the writer's stack runs no handler");

        run(&lua);

        let seen: Vec<String> = lua.load("return seen").eval().unwrap();
        assert_eq!(seen, ["1->2@2"]);
    }

    #[test]
    fn a_socket_write_runs_the_handler() {
        let (lua, _dirty) = lua_with_state();
        lua.load(r#"open = state("open", false) seen = "" open:on_change(function(now) seen = tostring(now) end)"#)
            .exec()
            .unwrap();
        promote_states(&lua);

        write_state(&lua, &shared::SetState { name: "open".into(), write: shared::StateWrite::Toggle }).unwrap();
        run(&lua);

        assert_eq!(lua.globals().get::<String>("seen").unwrap(), "true");
    }

    #[test]
    fn a_change_loop_stops_at_the_round_cap_whether_direct_or_through_a_derived_signal() {
        for subscribe in [
            "flip:on_change(function(now) runs = runs + 1 flip:set(not now) end)",
            "flip:map(function(v) return not v end):on_change(function(now) runs = runs + 1 flip:set(now) end)",
        ] {
            let (lua, _dirty) = lua_with_state();
            lua.load(format!("flip = state('flip', false) runs = 0 {subscribe} flip:set(true)")).exec().unwrap();

            run(&lua);
            assert_eq!(count(&lua, "runs"), MAX_ROUNDS as i64, "{subscribe}");
            run(&lua);
            assert_eq!(count(&lua, "runs"), MAX_ROUNDS as i64, "{subscribe}: the change left at the cap is dropped");
        }
    }

    #[test]
    fn a_map_answering_its_sources_own_table_runs_its_handler_once_per_change() {
        let (lua, _dirty) = lua_with_state();
        lua.load(
            r#"s = state("s", { list = { 1 } }) runs = 0
            s:map(function(v) return v.list end):on_change(function() runs = runs + 1 end)"#,
        )
        .exec()
        .unwrap();
        lua.load("s:set({ list = { 2 } })").exec().unwrap();
        run(&lua);
        assert_eq!(count(&lua, "runs"), 1);
    }

    #[test]
    fn a_queued_state_an_earlier_handler_writes_runs_its_handler_once() {
        for (rewrite, expected) in [(2, "0->2 "), (0, "")] {
            let (lua, _dirty) = lua_with_state();
            lua.load(format!(
                r#"a, b, seen = state("a", 0), state("b", 0), ""
                a:on_change(function() b:set({rewrite}) end)
                b:on_change(function(now, before) seen = seen .. before .. "->" .. now .. " " end)
                a:set(1) b:set(1)"#
            ))
            .exec()
            .unwrap();
            run(&lua);
            assert_eq!(lua.globals().get::<String>("seen").unwrap(), expected, "b rewritten to {rewrite}");
        }
    }

    #[test]
    fn a_raising_handler_keeps_the_value_and_the_next_handler_still_runs() {
        let (lua, _dirty) = lua_with_state();
        lua.load(
            r#"
            s = state("count", 0)
            ran = false
            s:on_change(function() error("broke") end)
            s:on_change(function() ran = true end)
            s:set(5)
            "#,
        )
        .exec()
        .unwrap();

        run(&lua);

        assert!(lua.globals().get::<bool>("ran").unwrap());
        assert_eq!(lua.load("return s:get()").eval::<i64>().unwrap(), 5);
    }

    #[test]
    fn take_removes_the_handlers_and_the_queued_writes() {
        let (lua, _dirty) = lua_with_state();
        lua.load(r#"s = state("count", 0) runs = 0 s:on_change(function() runs = runs + 1 end) s:set(1)"#)
            .exec()
            .unwrap();
        take(&lua);
        run(&lua);
        lua.load("s:set(2)").exec().unwrap();
        run(&lua);
        assert_eq!(count(&lua, "runs"), 0);
    }

    #[test]
    fn a_derived_signal_runs_its_handlers_once_per_change_until_taken() {
        let (lua, _dirty) = lua_with_state();
        lua.load(
            r#"
            n = state("n", 1)
            parity = computed({ n }, function(v) return v % 2 end)
            seen = {}
            parity:on_change(function(now, before) seen[#seen + 1] = before .. "->" .. now end)
            -- Nothing else holds this map, so only the watcher keeps it from collection.
            n:map(function(v) return v * 10 end):on_change(function(now) seen[#seen + 1] = "x" .. now end)
            parity:on_change(function() seen[#seen + 1] = "second" end)
            collectgarbage() collectgarbage()
            "#,
        )
        .exec()
        .unwrap();
        run(&lua);
        assert_eq!(lua.load("return #seen").eval::<i64>().unwrap(), 0, "registration reads a baseline, fires nothing");

        lua.load("n:set(3)").exec().unwrap();
        run(&lua);
        lua.load("n:set(4)").exec().unwrap();
        run(&lua);
        run(&lua);
        take(&lua);
        lua.load("n:set(5)").exec().unwrap();
        run(&lua);

        let seen: Vec<String> = lua.load("return seen").eval().unwrap();
        assert_eq!(seen, ["x30", "1->0", "second", "x40"], "an unchanged result fires nothing; take drops all");
    }
}
