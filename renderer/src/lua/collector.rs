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

#[derive(Clone, Copy, Default)]
struct Pace {
    /// Heap bytes the last finished cycle left, without the garbage made meanwhile.
    live: usize,
    /// What the cycle under way has left, so far, of the heap it began with. Garbage made meanwhile is not live:
    /// counted as such, a loop with no idle time let the heap drift to twice its peak.
    kept: usize,
    /// A cycle is part done.
    cycling: bool,
    /// Cycles still due whatever the heap's size, for [`request`].
    requested: u8,
}

/// Bytes at which a heap with `live` bytes left by its last cycle reaches `percent`.
fn mark(live: usize, percent: usize) -> usize {
    live + live.max(MIN_LIVE) / 100 * (percent - 100)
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
    *super::app_data_or_default::<Pace>(lua) = Pace { live: lua.used_memory(), ..Pace::default() };
}

/// Makes [`work`] run until a cycle that began after this call has ended. That takes two: Lua may be part way
/// through one that marked what was released since, even one big strings started, and doesn't say so.
pub(crate) fn request(lua: &Lua) {
    super::app_data_or_default::<Pace>(lua).requested = 2;
}

/// Spends up to `slice` on a cycle that is due or under way; true while it has more to do.
/// ponytail: one step marks a whole table, so a slice can overrun on a big one. Upgrade: a smaller `START`
/// for big heaps.
pub(crate) fn work(lua: &Lua, slice: Duration) -> bool {
    let before = lua.used_memory();
    // A copy: a finalizer may read a signal, and the budget that closes may overwrite the original.
    let mut pace = *super::app_data_or_default::<Pace>(lua);
    if !pace.cycling {
        if pace.requested == 0 && before < mark(pace.live, START) {
            return false;
        }
        (pace.cycling, pace.kept) = (true, before);
    }
    // Lua enters its sweep by freeing, in one step, every object newer than the newest live one: this table.
    // If it can't be made, the slice only runs long.
    let _head = lua.create_table();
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
    let used = lua.used_memory();
    pace.kept = (pace.kept + used).saturating_sub(before);
    if done {
        // `kept` is too low by what was made and freed within the cycle, which would set off [`relieve`].
        let live = pace.kept.max(pace.live).min(used);
        pace = Pace { live, requested: pace.requested.saturating_sub(1), ..Pace::default() };
    }
    *super::app_data_or_default::<Pace>(lua) = pace;
    pace.cycling || pace.requested > 0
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

        // No survivors: without a live object ahead of it, Lua frees the whole run in one step.
        lua.load("for i = 1, 20000 do local _ = { i } end").exec().unwrap();
        assert!(!collected(&lua), "config code never collects");

        let grown = lua.used_memory();
        let slices = std::iter::from_fn(|| work(&lua, Duration::ZERO).then_some(())).count();
        assert!(slices > 1, "the cycle is split over slices: {slices}");
        assert!(collected(&lua) && lua.used_memory() < grown / 2, "the last slice finishes it");
        assert!(!work(&lua, Duration::ZERO), "a finished cycle waits for new growth");
    }

    #[test]
    fn one_slice_a_frame_does_not_let_the_heap_drift_up() {
        let lua = lua_with_finalizer();
        lua.load("heap = {} for i = 1, 10000 do heap[i] = { i } end").exec().unwrap();
        collect(&lua);
        let live = lua.used_memory();
        let frame = lua.load("for i = 1, 600 do local _ = { i } end").into_function().unwrap();
        for _ in 0..3000 {
            frame.call::<()>(()).unwrap();
            assert!(lua.used_memory() < 3 * live, "{} bytes, {live} live", lua.used_memory());
            work(&lua, Duration::ZERO);
            assert!(!past_limit(&lua), "a getter would pay for a full collection");
        }
    }

    /// A `__gc` that sets `freed` on a global, and garbage to sweep for more than one slice.
    fn hold_a_finalizer(lua: &Lua) {
        lua.load(
            "held = setmetatable({}, { __gc = function() freed = true end }) for i = 1, 20000 do local _ = { i } end",
        )
        .exec()
        .unwrap();
    }

    fn freed(lua: &Lua) -> bool {
        lua.globals().get::<Option<bool>>("freed").unwrap().unwrap_or_default()
    }

    #[test]
    fn a_requested_cycle_frees_what_was_released_after_the_one_under_way_marked_it() {
        let lua = lua_with_finalizer();
        hold_a_finalizer(&lua);
        assert!((0..3).all(|_| work(&lua, Duration::ZERO)));
        lua.load("held = nil").exec().unwrap();
        request(&lua);
        while lua.app_data_ref::<Pace>().unwrap().cycling {
            work(&lua, Duration::ZERO);
        }
        assert!(!freed(&lua), "the cycle under way had marked it already");
        while work(&lua, Duration::ZERO) {}
        assert!(freed(&lua));
        assert!(!work(&lua, Duration::ZERO), "the request is over");
    }

    #[test]
    fn a_requested_cycle_is_a_new_one_when_big_strings_started_one_while_stopped() {
        let lua = lua_with_finalizer();
        hold_a_finalizer(&lua);
        lua.load("weak = setmetatable({ {} }, { __mode = 'v' })").exec().unwrap();
        lua.load("for i = 1, 1000000 do local _ = string.rep('x', 4096) if #weak == 0 then return end end error('marking never ended')")
            .exec()
            .unwrap();
        lua.load("held = nil").exec().unwrap();
        request(&lua);
        while work(&lua, Duration::ZERO) {}
        assert!(freed(&lua));
    }

    #[test]
    fn a_requested_cycle_starts_without_growth() {
        let lua = lua_with_finalizer();
        request(&lua);
        while work(&lua, Duration::ZERO) {}
        assert!(collected(&lua));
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
