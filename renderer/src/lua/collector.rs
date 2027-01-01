//! Runs Lua's garbage collector from Rust, in the gap after a turn's frames are sent.
//!
//! Lua's own pacing collects inside whichever allocation crosses its debt, so a getter pays, out of
//! its CPU budget and its frame, for garbage others left. The first budget therefore stops the native
//! collector, and the main loop calls [`work`] once the turn is flushed. Code that outruns the gaps is
//! bounded twice: [`relieve`] when a budget closes, [`catch_up`] inside code that runs under none, such
//! as `shell.lua` itself or an unbudgeted callback.

use std::time::{Duration, Instant};

use mlua::Lua;
use mlua::state::{GcIncParams, GcMode};

/// A cycle starts once the heap is this percentage of what the last one left.
const START: usize = 150;
/// Past this percentage the gaps are not keeping up, and the heap is collected where it stands.
const LIMIT: usize = 300;
/// Least live heap the percentages apply to, so a tiny heap does not cycle on every push.
const MIN_LIVE: usize = 512 << 10;

/// Lua's default work per step, as a percentage.
const STEP: i32 = 200;
/// Work per step while stopped. Lua 5.5 steps the collector for each large string a library call
/// builds (`luaL_pushresult`), stopped or not. Never 0, which means a whole cycle per step.
const FORCED_STEP: i32 = 1;

#[derive(Default)]
struct Pace {
    /// Heap bytes the last finished cycle left.
    live: usize,
    /// A cycle is part done.
    cycling: bool,
}

/// Bytes at which a heap with `live` bytes left by its last cycle reaches `percent`.
fn mark(live: usize, percent: usize) -> usize {
    live + live.max(MIN_LIVE) / 100 * (percent - 100)
}

fn finished(lua: &Lua) {
    *super::app_data_or_default::<Pace>(lua) = Pace { live: lua.used_memory(), cycling: false };
}

fn step_work(lua: &Lua, percent: i32) {
    lua.gc_set_mode(GcMode::Incremental(GcIncParams::default().step_multiplier(percent)));
}

/// Keeps collection out of the config code that follows. A config's own `collectgarbage("restart")`
/// lasts at most until the next call, which every outermost budget makes.
pub(crate) fn stop(lua: &Lua) {
    lua.gc_stop();
    step_work(lua, FORCED_STEP);
}

fn past_limit(lua: &Lua) -> bool {
    let live = lua.app_data_ref::<Pace>().map_or(0, |pace| pace.live);
    lua.used_memory() > mark(live, LIMIT)
}

/// Hands pacing back to Lua, until the next budget, once unbudgeted code is past the limit. The
/// instruction hook calls it: such code may run for seconds before the main loop's next gap.
pub(crate) fn catch_up(lua: &Lua) {
    if !lua.gc_is_running() && past_limit(lua) {
        step_work(lua, STEP);
        lua.gc_restart();
    }
}

/// Runs a full collection.
pub(crate) fn collect(lua: &Lua) {
    let _ = lua.gc_collect();
    finished(lua);
}

/// Spends up to `slice` on a cycle that is due or under way; true while it has more to do.
/// ponytail: one step marks a whole table, or frees a whole run of new garbage, so a slice can overrun on
/// a big heap. Upgrade: a smaller `START` for big heaps.
pub(crate) fn work(lua: &Lua, slice: Duration) -> bool {
    {
        let mut pace = super::app_data_or_default::<Pace>(lua);
        if !pace.cycling && lua.used_memory() < mark(pace.live, START) {
            return false;
        }
        pace.cycling = true;
    }
    // No app data stays borrowed here: a finalizer may read a signal.
    let started = Instant::now();
    step_work(lua, STEP);
    let done = loop {
        if lua.gc_step().unwrap_or(true) {
            break true;
        }
        if started.elapsed() >= slice {
            break false;
        }
    };
    step_work(lua, FORCED_STEP);
    if done {
        finished(lua);
    }
    !done
}

/// Bounds the heap when config code allocates faster than the gaps collect. Called after the
/// outermost budget closes, so its cost is never charged to a getter.
pub(crate) fn relieve(lua: &Lua) {
    if past_limit(lua) {
        collect(lua);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stopped VM whose next finished cycle sets `collected`.
    fn lua_with_finalizer() -> Lua {
        let lua = Lua::new();
        collect(&lua);
        stop(&lua);
        lua.load("setmetatable({}, { __gc = function() collected = true end })").exec().unwrap();
        lua
    }

    fn collected(lua: &Lua) -> bool {
        lua.globals().get::<Option<bool>>("collected").unwrap().unwrap_or_default()
    }

    #[test]
    fn a_stopped_collector_runs_only_in_slices_and_only_once_enough_has_grown() {
        let lua = lua_with_finalizer();
        assert!(!work(&lua, Duration::MAX) && !collected(&lua), "nothing has grown yet");

        // Survivors between the garbage: Lua frees an unbroken run of it in one step.
        lua.load("kept = {} for i = 1, 20000 do local t = { i } if i % 10 == 0 then kept[i] = t end end")
            .exec()
            .unwrap();
        assert!(!collected(&lua), "config code never collects");

        let grown = lua.used_memory();
        let slices = std::iter::from_fn(|| work(&lua, Duration::ZERO).then_some(())).count();
        assert!(slices > 1, "the cycle is split over slices: {slices}");
        assert!(collected(&lua) && lua.used_memory() < grown / 2, "the last slice finishes it");
        assert!(!work(&lua, Duration::ZERO), "a finished cycle waits for new growth");
    }

    #[test]
    fn a_heap_the_gaps_never_reach_is_collected_when_a_budget_closes() {
        let lua = lua_with_finalizer();
        relieve(&lua);
        assert!(!collected(&lua));
        lua.load("for i = 1, 100000 do local _ = { i } end").exec().unwrap();
        relieve(&lua);
        assert!(collected(&lua));
    }
}
