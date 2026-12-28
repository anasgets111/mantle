//! `delay` and `pulse`: signals driven by a clock rather than a write. Each keeps only its clock
//! in Rust and the values it holds as user values on its userdata (see `SignalKind::Computed`);
//! a read arms a wake, which the poll loop turns into a write of the signal's own cell. Each
//! is also read once per turn after its source changes, so it counts a change nothing read.

use std::cell::Cell;
use std::time::{Duration, Instant};

use mlua::{Lua, Value};

use super::tracking::current_clock;
use super::{
    CellId, CpuBudget, FIRST_SOURCE_SLOT, HELD, HELD_SLOT, PENDING_SLOT, READ_AT_SLOT, Signal, SignalKind,
    equality::compare, note_read, registry, source_at, untracked, write_clock, written_since,
};

/// The same table or an equal one: a source that builds its table anew each read has not changed.
/// Tables [`compare`] gives up on count as a change until the hold is `due`, then as the same, so a
/// hold over them ends, though it ends once per change upstream even when nothing in them changed.
fn same(a: &Value, b: &Value, due: bool) -> bool {
    a == b || compare(a, b).unwrap_or(due)
}

struct DelayCell {
    held: Value,
    pending: Option<(Value, Instant)>,
}

struct PulseCell {
    /// The source value this signal last read. Seeded at construction, so a pulse starts low and
    /// fires on the first change rather than on the pass that built it.
    seen: Value,
    /// When the window closes, while one is open.
    until: Option<Instant>,
}

/// The earliest moment a clock-driven signal has to be re-read -- a `delay`'s hold coming due or
/// a `pulse`'s window closing -- read by the poll loop as its timeout; `None` keeps the loop
/// timeout-free (ADR-0124). One entry per signal: its due wake writes its cell, so only its
/// readers resolve again (ADR-0275).
#[derive(Default)]
struct WakeDeadline(Vec<(Instant, CellId)>);

fn arm_wake(lua: &Lua, due: Instant, cell: CellId) {
    let mut slot = crate::lua::app_data_or_default::<WakeDeadline>(lua);
    slot.0.retain(|(_, armed)| *armed != cell);
    slot.0.push((due, cell));
}

/// When the poll loop has to wake for a pending `delay` or `pulse`, if any.
pub fn next_wake_deadline(lua: &Lua) -> Option<Instant> {
    lua.app_data_ref::<WakeDeadline>().and_then(|slot| slot.0.iter().map(|(due, _)| *due).min())
}

/// Takes the cells of the signals come due; the caller writes them.
pub fn take_due_wake(lua: &Lua, now: Instant) -> Vec<CellId> {
    let Some(mut slot) = lua.app_data_mut::<WakeDeadline>() else { return Vec::new() };
    let (due, later): (Vec<_>, Vec<_>) = slot.0.drain(..).partition(|(at, _)| *at <= now);
    slot.0 = later;
    due.into_iter().map(|(_, cell)| cell).collect()
}

/// The write clock at the last [`follow_unread`].
struct Followed(u64);

/// Reads each `delay` and `pulse` whose source or wake was written since the last call and its own
/// last read, so one nothing reads still sees each change and counts from it. One a handler read is
/// skipped: a source building a table [`compare`] gives up on would read as changed again, and re-arm
/// at every wake. Once per turn, after the `on_change` handlers. A raise is left to a reader's pass to
/// report.
// ponytail: a hold counts from the turn that saw the write, and a change reverted within one turn
// is unseen; sampling in the writer would need a Lua handle every writer lacks.
pub fn follow_unread(lua: &Lua) {
    let since = lua.app_data_ref::<Followed>().map_or(0, |followed| followed.0);
    // Nothing written since the last follow: skip the scan, so idle turns stay free.
    if current_clock() == since {
        return;
    }
    let Ok(held) = registry(lua, HELD) else { return };
    let written = held.pairs::<u64, mlua::AnyUserData>().filter_map(Result::ok).filter(|(own, ud)| {
        let read_at = ud.nth_user_value::<Option<u64>>(READ_AT_SLOT).ok().flatten().unwrap_or(0);
        watched(ud, CellId(*own)).is_ok_and(|cells| written_since(since.max(read_at), &cells))
    });
    for (_, ud) in written.collect::<Vec<_>>() {
        let _ = untracked(lua, || super::read(lua, &ud));
    }
    lua.set_app_data(Followed(current_clock()));
}

/// A `delay` or `pulse`'s own cell, which its wake writes, and its source's.
fn watched(ud: &mlua::AnyUserData, own: CellId) -> mlua::Result<[CellId; 2]> {
    let source = match source_at(ud, FIRST_SOURCE_SLOT)? {
        Signal(SignalKind::Derived(source)) => match &source.borrow::<Signal>()?.0 {
            SignalKind::Computed { out, .. } => out.cell,
            SignalKind::Delayed { cell, .. } | SignalKind::Pulse { cell, .. } => *cell,
            _ => own,
        },
        source => source.cell_id().unwrap_or(own),
    };
    Ok([own, source])
}

/// A `delay`'s read: the held value, adopting a pending one once it has held for `hold`.
pub(super) fn read_delayed(
    lua: &Lua,
    ud: &mlua::AnyUserData,
    hold: Duration,
    due: &Cell<Option<Instant>>,
    own: CellId,
) -> mlua::Result<Value> {
    // Recurses into the source, so it claims a nesting level for the reason `Computed` does.
    // Unguarded, a long enough chain exhausted the Rust stack and aborted `mantle check` before
    // any cap could answer.
    let _budget = CpuBudget::enter(lua, None)?;
    let fresh = source_at(ud, FIRST_SOURCE_SLOT)?.get_value(lua)?;
    let pending = due.get().map(|at| mlua::Result::Ok((ud.nth_user_value(PENDING_SLOT)?, at))).transpose()?;
    let mut cell = DelayCell { held: ud.nth_user_value(HELD_SLOT)?, pending };
    note_read(lua, own);
    let answer = cell.follow(fresh, hold, crate::lua::timer::now(lua), |at| arm_wake(lua, at, own));
    let (pending, at) = cell.pending.unzip();
    due.set(at);
    ud.set_nth_user_value(HELD_SLOT, cell.held)?;
    ud.set_nth_user_value(PENDING_SLOT, pending)?;
    ud.set_nth_user_value(READ_AT_SLOT, write_clock(lua))?;
    Ok(answer)
}

/// A `pulse`'s read: whether its window is open, opening or restarting it on a changed source.
pub(super) fn read_pulse(
    lua: &Lua,
    ud: &mlua::AnyUserData,
    hold: Duration,
    until: &Cell<Option<Instant>>,
    own: CellId,
) -> mlua::Result<Value> {
    // Recurses into the source too, so it claims a nesting level as `read_delayed` does.
    let _budget = CpuBudget::enter(lua, None)?;
    let fresh = source_at(ud, FIRST_SOURCE_SLOT)?.get_value(lua)?;
    let mut cell = PulseCell { seen: ud.nth_user_value(HELD_SLOT)?, until: until.get() };
    note_read(lua, own);
    let open = cell.fire(fresh, hold, crate::lua::timer::now(lua), |at| arm_wake(lua, at, own));
    until.set(cell.until);
    ud.set_nth_user_value(HELD_SLOT, cell.seen)?;
    ud.set_nth_user_value(READ_AT_SLOT, write_clock(lua))?;
    Ok(Value::Boolean(open))
}

impl DelayCell {
    /// One read: the value to answer now, and whether to arm a wake for later. Split from the
    /// signal so the clock is a parameter.
    fn follow(&mut self, fresh: Value, hold: Duration, now: Instant, arm: impl FnOnce(Instant)) -> Value {
        if same(&fresh, &self.held, false) {
            self.pending = None;
            return self.held.clone();
        }
        let due = match &self.pending {
            Some((pending, due)) if same(pending, &fresh, now >= *due) => *due,
            _ => now + hold,
        };
        if now >= due {
            self.held = fresh;
            self.pending = None;
        } else {
            self.pending = Some((fresh, due));
            arm(due);
        }
        self.held.clone()
    }
}

impl PulseCell {
    /// One read: whether the window is open now, and whether to arm a wake for its close. Split
    /// from the signal so the clock is a parameter, the way [`DelayCell::follow`] is.
    ///
    /// A change while a window is already open restarts it rather than extending the old one,
    /// which is what `restart()` does to a running `SequentialAnimation`. The window is not
    /// re-armed once it has closed, so a source that holds its new value pulses once.
    fn fire(&mut self, fresh: Value, hold: Duration, now: Instant, arm: impl FnOnce(Instant)) -> bool {
        let unchanged = same(&fresh, &self.seen, self.until.is_some_and(|until| now >= until));
        // Kept even when unchanged, so the turn's next read of a table `compare` gives up on is this one.
        self.seen = fresh;
        if !unchanged {
            self.until = Some(now + hold);
        }
        if let Some(until) = self.until.filter(|until| now < *until) {
            arm(until);
            true
        } else {
            self.until = None;
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::lua_with_state;
    use super::*;

    #[test]
    fn a_delayed_signal_answers_the_old_value_until_the_source_has_held_the_new_one() {
        let mut cell = DelayCell { held: Value::Boolean(true), pending: None };
        let t0 = Instant::now();
        let hold = Duration::from_millis(147);
        let mut armed = None;
        assert_eq!(cell.follow(Value::Boolean(false), hold, t0, |due| armed = Some(due)), Value::Boolean(true));
        assert_eq!(armed, Some(t0 + hold), "the first read of a change arms the wake");
        assert_eq!(cell.follow(Value::Boolean(false), hold, t0 + hold / 2, |_| ()), Value::Boolean(true));
        assert_eq!(cell.follow(Value::Boolean(false), hold, t0 + hold, |_| ()), Value::Boolean(false));
        // A change that returns before its hold elapses is cancelled outright.
        let later = t0 + hold + Duration::from_millis(1);
        cell.follow(Value::Boolean(true), hold, later, |_| ());
        assert_eq!(
            cell.follow(Value::Boolean(false), hold, later + Duration::from_millis(1), |_| ()),
            Value::Boolean(false)
        );
        assert!(cell.pending.is_none());
        assert_eq!(cell.follow(Value::Boolean(false), hold, later + hold, |_| ()), Value::Boolean(false));
    }

    /// A source that builds a table of the same entries on every read has not changed.
    #[test]
    fn delay_and_pulse_see_an_equal_fresh_table_as_unchanged() {
        let lua = mlua::Lua::new();
        let table = || Value::Table(lua.load("return { 1, 2, kind = 'x', run = print }").eval().unwrap());
        let (now, hold) = (Instant::now(), Duration::from_millis(100));
        let mut cell = DelayCell { held: table(), pending: None };
        let mut armed = false;
        cell.follow(table(), hold, now, |_| armed = true);
        assert!(!armed && cell.pending.is_none(), "an equal table arms nothing");
        let mut other = DelayCell { held: Value::Integer(0), pending: None };
        other.follow(Value::Integer(1), hold, now, |_| ());
        other.follow(Value::Integer(2), hold, now + hold / 2, |_| ());
        assert_eq!(
            other.follow(Value::Integer(2), hold, now + hold, |_| ()),
            Value::Integer(0),
            "a new value restarts the hold"
        );
        let mut pulse = PulseCell { seen: table(), until: None };
        assert!(!pulse.fire(table(), hold, now, |_| armed = true) && !armed, "and opens no window");
    }

    /// Fresh tables sharing a subtable, which `same_value` cannot compare, settle after one hold.
    #[test]
    fn a_delay_over_tables_it_cannot_compare_adopts_the_value_and_stops_waking() {
        let (lua, _dirty) = lua_with_state();
        let t0 = Instant::now();
        lua.set_app_data(crate::lua::timer::SimClock(t0));
        lua.load(
            r#"src = state("src", { items = { 1, 2 } })
            local copy = src:map(function(v) return { items = v.items, n = #v.items } end)
            held, flash = delay(copy, 100), pulse(copy, 100)
            src:set({ items = { 1, 2, 3 } })"#,
        )
        .exec()
        .unwrap();
        assert_eq!(lua.load("return held:get().n").eval::<i64>().unwrap(), 2, "held until the hold elapses");
        assert!(lua.load("return flash:get()").eval::<bool>().unwrap(), "the change opens a window");
        let deadline = next_wake_deadline(&lua).expect("a change arms a wake");
        lua.set_app_data(crate::lua::timer::SimClock(deadline));
        let woke = take_due_wake(&lua, deadline);
        assert_eq!(woke.len(), 2);
        // The wake's turn reads both in `follow_unread`, then in their readers' pass, under one memo.
        woke.into_iter().for_each(|cell| _ = super::super::note_write(cell));
        let memo = super::super::EvaluationMemo::enter(&lua);
        follow_unread(&lua);
        assert_eq!(lua.load("return held:get().n").eval::<i64>().unwrap(), 3, "the new value is adopted");
        assert!(!lua.load("return flash:get()").eval::<bool>().unwrap(), "the window closes");
        drop(memo);
        assert!(next_wake_deadline(&lua).is_none(), "and nothing is armed again");
    }

    #[test]
    fn an_unread_delay_counts_each_change_from_the_turn_it_lands() {
        let (lua, _dirty) = lua_with_state();
        lua.load(
            r#"src, other, runs = state("src", true), state("other", 0), 0
            held = delay(src:map(function(v) runs = runs + 1 return v end), 700)
            chained = delay(delay(src, 300), 300)"#,
        )
        .exec()
        .unwrap();
        let (t0, ms) = (Instant::now(), Duration::from_millis);
        let held = || lua.load("return held:get()").eval::<bool>().unwrap();
        let runs = || lua.globals().get::<i64>("runs").unwrap();
        // One poll turn that writes `write`, with nothing reading the delay.
        let turn = |at, write: &str| {
            lua.load(write).exec().unwrap();
            lua.set_app_data(crate::lua::timer::SimClock(at));
            take_due_wake(&lua, at).into_iter().for_each(|cell| _ = super::super::note_write(cell));
            follow_unread(&lua);
        };
        turn(t0, "src:set(false)");
        let before = runs();
        turn(t0 + ms(300), "other:set(1)");
        assert_eq!(runs(), before, "an idle or unrelated turn reads no source");
        turn(t0 + ms(600), "");
        let chained = lua.load("return chained:get()").eval::<bool>().unwrap();
        assert!(!chained, "a delay over a delay follows the inner one's wake");
        turn(t0 + ms(700), "");
        turn(t0 + ms(2000), "src:set(true)");
        assert!(!held(), "false was adopted unread, and the new change holds");
        turn(t0 + ms(2100), "src:set(false)");
        turn(t0 + ms(2200), "src:set(true)");
        turn(t0 + ms(2850), "");
        assert!(!held(), "the change reverted at 2100 was dropped");
        turn(t0 + ms(2900), "");
        assert!(held(), "the hold counts from the write at 2200");
    }

    #[test]
    fn an_unread_pulse_counts_each_change_from_the_turn_it_lands() {
        let (lua, _dirty) = lua_with_state();
        lua.load(r#"open = state("open", false) flash = pulse(open, 300)"#).exec().unwrap();
        let (t0, ms) = (Instant::now(), Duration::from_millis);
        let turn = |at, write: &str| {
            lua.load(write).exec().unwrap();
            lua.set_app_data(crate::lua::timer::SimClock(at));
            take_due_wake(&lua, at).into_iter().for_each(|cell| _ = super::super::note_write(cell));
            follow_unread(&lua);
        };
        let flash = || lua.load("return flash:get()").eval::<bool>().unwrap();
        turn(t0, "open:set(true)");
        turn(t0 + ms(400), "");
        assert!(!flash(), "the window closed unread, and a later read opens none");
        assert!(next_wake_deadline(&lua).is_none(), "and nothing is armed again");
        turn(t0 + ms(500), "open:set(false)");
        turn(t0 + ms(1000), "open:set(true)");
        assert!(flash(), "the unread close was seen, so opening again is a change");
    }

    /// `on_change` handlers read before `follow_unread`, outside its memo, so each builds its own table.
    #[test]
    fn a_hold_over_tables_it_cannot_compare_ends_when_only_a_handler_reads_it() {
        for clock in ["pulse", "delay"] {
            let (lua, _dirty) = lua_with_state();
            lua.load(format!(
                r#"src, runs = state("src", {{ {{}} }}), 0
                local copy = src:map(function(v) return {{ v[1] }} end)
                {clock}(copy, 300):map(function(v) return v end):on_change(function() runs = runs + 1 end)"#
            ))
            .exec()
            .unwrap();
            let mut now = Instant::now();
            let turn = |now| {
                lua.set_app_data(crate::lua::timer::SimClock(now));
                take_due_wake(&lua, now).into_iter().for_each(|cell| _ = super::super::note_write(cell));
                super::super::run_state_handlers(&lua);
                follow_unread(&lua);
            };
            turn(now);
            // Whatever the first reads opened runs out before the change under test.
            for _ in 0..2 {
                now += Duration::from_millis(300);
                turn(now);
            }
            assert!(next_wake_deadline(&lua).is_none(), "{clock} settles after it is built");
            lua.load("src:set({ { 1 } }) runs = 0").exec().unwrap();
            turn(now);
            turn(next_wake_deadline(&lua).expect("the change arms a wake"));
            assert!(next_wake_deadline(&lua).is_none(), "{clock} arms nothing again");
            assert!(lua.globals().get::<i64>("runs").unwrap() > 0, "{clock} ran its handler");
        }
    }

    #[test]
    fn delay_refuses_a_hold_shorter_than_a_millisecond() {
        let (lua, _dirty) = lua_with_state();
        lua.load(r#"open = state("open", false)"#).exec().unwrap();
        for refused in ["delay(open, 0)", "delay(open, 0.1)"] {
            // 0.1 ms rounds to no milliseconds at all, so a hold that reads as positive would
            // adopt on the very next poll and never hold anything.
            let err = lua.load(refused).exec().unwrap_err().to_string();
            assert!(err.contains("[1, 60000]"), "{refused}: {err}");
        }
    }

    /// The clock is a parameter, so the window is exercised without sleeping through it.
    #[test]
    fn a_pulse_opens_on_a_change_restarts_on_the_next_one_and_closes_by_itself() {
        let hold = Duration::from_millis(100);
        let start = Instant::now();
        let mut cell = PulseCell { seen: Value::Integer(0), until: None };

        assert!(!cell.fire(Value::Integer(0), hold, start, |_| ()), "an unchanged source never fires");
        let mut armed = None;
        assert!(cell.fire(Value::Integer(1), hold, start, |due| armed = Some(due)));
        assert_eq!(armed, Some(start + hold), "an open window arms the close");
        // The source holds its new value: the window stays open on its own, then shuts once.
        assert!(cell.fire(Value::Integer(1), hold, start + Duration::from_millis(50), |_| ()));
        assert!(!cell.fire(Value::Integer(1), hold, start + hold, |_| ()), "the window closes at its due time");
        assert!(!cell.fire(Value::Integer(1), hold, start + hold * 2, |_| ()), "and does not reopen");

        // A second change mid-window restarts it rather than extending the first, which is what
        // `restart()` does to a running animation.
        let reopened = start + hold * 2;
        assert!(cell.fire(Value::Integer(2), hold, reopened, |_| ()));
        let mut armed = None;
        assert!(cell.fire(Value::Integer(3), hold, reopened + Duration::from_millis(60), |due| armed = Some(due)));
        assert_eq!(armed, Some(reopened + Duration::from_millis(60) + hold));
    }

    #[test]
    fn pulse_is_a_global_that_starts_low_fires_on_a_write_and_arms_the_poll_deadline() {
        let (lua, _dirty) = lua_with_state();
        lua.load(r#"clicks = state("clicks", 0) flashing = pulse(clicks, 1)"#).exec().unwrap();
        assert!(!lua.load("return flashing:get()").eval::<bool>().unwrap(), "a pulse starts low");
        assert!(next_wake_deadline(&lua).is_none(), "and arms nothing until something changes");

        lua.load("clicks:set(1)").exec().unwrap();
        assert!(lua.load("return flashing:get()").eval::<bool>().unwrap());
        let deadline = next_wake_deadline(&lua).expect("a deadline was armed");
        lua.set_app_data(crate::lua::timer::SimClock(deadline));
        assert!(!take_due_wake(&lua, deadline).is_empty());
        assert!(!lua.load("return flashing:get()").eval::<bool>().unwrap(), "the window closed");

        for refused in ["pulse(clicks, 0)", "pulse(clicks, 0.1)"] {
            let err = lua.load(refused).exec().unwrap_err().to_string();
            assert!(err.contains("[1, 60000]"), "{refused}: {err}");
        }
        lua.globals().set("handle", lua.create_any_userdata(7u32).unwrap()).unwrap();
        let err = lua.load("pulse(handle, 50)").exec().unwrap_err().to_string();
        assert!(err.contains("Signal"), "{err}");

        // Read-only for the same reason every other engine-written signal is: the only thing that
        // may open the window is the source changing.
        let err = lua.load("flashing:set(true)").exec().unwrap_err().to_string();
        assert!(err.contains("a pulse"), "{err}");
    }
}
