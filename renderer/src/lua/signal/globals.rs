use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use mlua::{AnyUserData, IntoLua, Lua, Table, Value, Variadic};

use crate::geometry::LogicalRect;
use crate::lua::json::to_json;
use crate::lua::location::Site;
use crate::lua::luacats::{As, Generic, LuaType, SignalOf, lua_fn};
use crate::lua::marshal::preview_for_error;
use crate::lua::marshal::{Num, a_type, list_entries, out_of_range, rect_table};

use super::budget::install_hook;
use super::equality::{is_comparable_literal, literal_was_edited, same_value};
use super::tracking::Output;
use super::{
    CellId, DirtyFlag, HELD_SLOT, Signal, SignalKind, before_slot, from_userdata, is_signal, new_derived, next_cell_id,
};

/// Applies an `mantle set`/`toggle` to named `state` (ADR-0112), using `set`'s marshalling and
/// dirty checks. Refuses missing state or non-boolean toggle values, the two keybind/config
/// mismatches.
pub fn write_state(lua: &Lua, set: &shared::SetState) -> Result<(), String> {
    let (signal, seed) = lua
        .app_data_ref::<StateRegistry>()
        .filter(|registry| registry.2.contains(&set.name))
        .and_then(|registry| registry.0.get(&set.name).cloned())
        .ok_or_else(|| format!("this config declares no state({:?}, ...)", set.name))?;
    let value = match &set.write {
        shared::StateWrite::Set(json) => {
            crate::lua::json::to_lua(lua, json).map_err(|err| format!("the value does not convert to Lua: {err}"))?
        }
        shared::StateWrite::Toggle => match signal.get_value(lua) {
            Ok(Value::Boolean(current)) => Value::Boolean(!current),
            Ok(other) => return Err(format!("it holds {}, and only a boolean toggles", other.type_name())),
            Err(err) => return Err(format!("its value could not be read: {err}")),
        },
        // Back to the declared initial when it already holds the value: the scalar comparison
        // `literal_was_edited` makes, so `1` and `1.0` are the same value and a table never is.
        shared::StateWrite::ToggleTo(json) => {
            let wanted = crate::lua::json::to_lua(lua, json)
                .map_err(|err| format!("the value does not convert to Lua: {err}"))?;
            let current = signal.get_value(lua).map_err(|err| format!("its value could not be read: {err}"))?;
            if literal_was_edited(&current, &wanted) == Some(false) {
                seed.value(lua).map_err(|err| format!("its initial value could not be copied: {err}"))?
            } else {
                wanted
            }
        }
    };
    let previous = signal.reseed(value).map_err(|err| format!("refused at the marshalling boundary: {err}"))?;
    super::state_handlers::note_write(lua, &signal, previous);
    Ok(())
}

/// A `reset_on_close` entry (ADR-0289): a `state` or a `scroll` handle, the two a closing surface
/// can write back; anything else is refused by kind.
pub(crate) fn reset_target(value: &Value) -> Result<Signal, String> {
    let signal = match value {
        Value::UserData(ud) => from_userdata(ud),
        _ => None,
    };
    match signal {
        Some(signal @ Signal(SignalKind::State { .. } | SignalKind::Scroll { .. })) => Ok(signal),
        Some(other) => Err(format!("{} signal", other.0.describe())),
        None => Err(a_type(value)),
    }
}

/// Writes `signal` back when the surface listing it closes: a state to the initial its latest
/// declaration gave, which is what `mantle toggle` restores, as an ordinary write that runs its
/// `on_change`; a scroll to the top.
pub(crate) fn reset(lua: &Lua, signal: &Signal) {
    match &signal.0 {
        SignalKind::Scroll { .. } => {
            if let Some(handle) = signal.scroll_handle() {
                handle.set_changed(Value::Number(0.0));
            }
        }
        SignalKind::State { id, cell, .. } => {
            let seed = lua.app_data_ref::<StateRegistry>().and_then(|registry| {
                registry.0.values().find(|(held, _)| held.cell_id() == Some(*id)).map(|(_, seed)| seed.clone())
            });
            let Some(seed) = seed.filter(|seed| !same_value(&cell.borrow(), &seed.copy)) else { return };
            if let Ok(initial) = seed.value(lua)
                && let Ok(previous) = signal.reseed(initial)
            {
                super::state_handlers::note_write(lua, signal, previous);
            }
        }
        _ => {}
    }
}

/// The name `state` gave the cell `id`, for a handler's log line.
pub(super) fn state_name(lua: &Lua, id: CellId) -> String {
    let registry = lua.app_data_ref::<StateRegistry>();
    let named = registry.as_ref().and_then(|registry| {
        registry.0.iter().find(|(_, (signal, _))| signal.cell_id() == Some(id)).map(|(name, _)| name.clone())
    });
    named.unwrap_or_else(|| "?".to_string())
}

/// The evaluation's output reached the screen, so its names are the ones a bare `mantle set` lists.
/// Also the names `write_state` accepts. The registry itself keeps a removed state's value, so
/// redeclaring it after a reload finds it there.
pub fn promote_states(lua: &Lua) {
    if let Some(mut registry) = lua.app_data_mut::<StateRegistry>() {
        registry.2 = registry.1.clone();
    }
}

/// A bare `mantle set`'s lines, sorted: each promoted state as `name<TAB>value`, the value compact
/// JSON so `mantle set` reads it back. A value JSON cannot hold (a function, a number-keyed table
/// that is not a list) prints the name alone, so one such state does not hide the others.
pub fn declared_states(lua: &Lua) -> Vec<String> {
    let Some(registry) = lua.app_data_ref::<StateRegistry>() else { return Vec::new() };
    let mut lines: Vec<String> = (registry.2.iter())
        .filter_map(|name| Some((name, registry.0.get(name)?)))
        .map(|(name, (signal, _))| {
            let json = signal.get_value(lua).ok().and_then(|value| to_json(lua, value, Default::default()).ok());
            json.map_or_else(|| name.clone(), |json| format!("{name}\t{json}"))
        })
        .collect();
    lines.sort_unstable();
    lines
}

/// Whether config called `hover(name)`. `crate::wayland` checks first, so configs without tooltip
/// or hover expansion pay no tree clone, walk, or signal writes at pointer-report rate.
pub fn any_hover_registered(lua: &Lua) -> bool {
    lua.app_data_ref::<HoverRegistry>().is_some_and(|registry| !registry.0.is_empty())
}

/// Whether config called `focused(name)` or `focus_visible(name)`, so configs without one skip the
/// focus-within walk.
pub fn any_focused_registered(lua: &Lua) -> bool {
    let focus = ..=SlotKind::Visible as usize;
    lua.app_data_ref::<SlotRegistry>().is_some_and(|registry| registry.0[focus].iter().any(|slots| !slots.is_empty()))
}

/// Whether config called `pointer(name)`, so configs without one skip the pointer walk.
pub fn any_pointer_registered(lua: &Lua) -> bool {
    lua.app_data_ref::<SlotRegistry>().is_some_and(|registry| !registry.0[SlotKind::Pointer as usize].is_empty())
}

/// ADR-0044 decision 5 state registry: name preserves last-click values across in-place reloads;
/// the stored literal detects an edited initial, which wins over live state (the wallpaper case).
/// In `Lua::set_app_data`, so ADR-0044 decision 4's persistent VM preserves it and a replaced
/// Renderer starts without it. The first set is the names declared since [`begin_evaluation`], the
/// second the one [`promote_states`] last took, which a bare `mantle set` lists.
#[derive(Default)]
struct StateRegistry(HashMap<String, (Signal, Seed)>, HashSet<String>, HashSet<String>);

/// A `state`'s declared initial, which its cell shares, and a copy no config can reach, since a table
/// changed in place and `:set` again (a documented write) changes the declared one too.
#[derive(Clone)]
struct Seed {
    declared: Value,
    copy: Value,
}

impl Seed {
    fn new(lua: &Lua, declared: Value) -> mlua::Result<Self> {
        Ok(Self { copy: copy_plain(lua, &declared)?, declared })
    }

    /// The initial to write back: the declared table while unchanged, so a config may compare against
    /// it, else a fresh copy.
    fn value(&self, lua: &Lua) -> mlua::Result<Value> {
        if same_value(&self.declared, &self.copy) { Ok(self.declared.clone()) } else { copy_plain(lua, &self.copy) }
    }
}

/// `value` with each plain table in it copied once, so cycles end. A table with a metatable, a
/// function, userdata and keys stay the same objects.
fn copy_plain(lua: &Lua, value: &Value) -> mlua::Result<Value> {
    let mut copies = HashMap::new();
    let mut unfilled = Vec::new();
    let mut copy = |value: Value, unfilled: &mut Vec<(Table, Table)>| match value {
        Value::Table(table) if table.metatable().is_none() => {
            if let Some(copy) = copies.get(&table.to_pointer()) {
                return Ok(Value::Table(Table::clone(copy)));
            }
            let copy = lua.create_table()?;
            copies.insert(table.to_pointer(), copy.clone());
            unfilled.push((table, copy.clone()));
            Ok(Value::Table(copy))
        }
        other => mlua::Result::Ok(other),
    };
    let root = copy(value.clone(), &mut unfilled)?;
    // A worklist, not recursion: a deeply nested table would exhaust the Rust stack.
    while let Some((table, into)) = unfilled.pop() {
        for pair in table.pairs::<Value, Value>() {
            let (key, value) = pair?;
            into.raw_set(key, copy(value, &mut unfilled)?)?;
        }
    }
    Ok(root)
}

/// Called by `Loader` before each evaluation: only a second, different seed within one evaluation
/// is a conflict, while one differing from the last evaluation's is an edit. The evaluation may
/// change what any build reads without writing a cell, so it counts as writing every one.
pub fn begin_evaluation(lua: &Lua) {
    super::note_everything_written();
    super::image_status::shrink(lua);
    super::budget::forget_frame_warnings(lua);
    if let Some(mut registry) = lua.app_data_mut::<StateRegistry>() {
        registry.1.clear();
    }
}

/// Every state's signal, seed and value, and the declared names, for [`restore_states`].
pub(crate) struct SavedStates(Vec<(String, Signal, Seed, Value)>, HashSet<String>);

pub(crate) fn save_states(lua: &Lua) -> mlua::Result<SavedStates> {
    let registry = crate::lua::app_data_or_default::<StateRegistry>(lua);
    let states = registry
        .0
        .iter()
        .map(|(name, (signal, seed))| Ok((name.clone(), signal.clone(), seed.clone(), signal.get_value(lua)?)));
    Ok(SavedStates(states.collect::<mlua::Result<_>>()?, registry.1.clone()))
}

/// The evaluation failed: the scene still up gets back the seeds, the names and each value an edited
/// initial replaced.
pub(crate) fn restore_states(lua: &Lua, SavedStates(states, names): SavedStates) {
    let mut registry = crate::lua::app_data_or_default::<StateRegistry>(lua);
    registry.1 = names;
    for (name, signal, seed, value) in states {
        let replaced = registry.0.insert(name, (signal.clone(), seed.clone()));
        if replaced.is_some_and(|(_, new)| literal_was_edited(&new.declared, &seed.declared) == Some(true)) {
            // Refused only when the config made its own table invalid in place.
            let _ = signal.reseed(value);
        }
    }
}

/// `hover(name)` registry (ADR-0062 decision 2), name-keyed across reloads so a tooltip stays open
/// through config edits. Separate from [`StateRegistry`], or `state("volume", 0)` and
/// `hover("volume")` would collide and confuse `signal:set()`.
#[derive(Default)]
struct HoverRegistry(HashMap<String, (Signal, Signal)>);

/// `focused`, `focus_visible`, `has_selection`, `drop_hover`, `pointer`, `scroll` and `geometry`
/// signals, one name-keyed map per [`SlotKind`], kept across reloads like [`HoverRegistry`]: a reload
/// keeps a scroll offset rather than jumping an open panel to top (ADR-0069 decision 2), and a
/// measured rect rather than answering zero until the next pass. The count is the `has_selection`
/// names the last selection sweep kept.
#[derive(Default)]
struct SlotRegistry([HashMap<String, Signal>; 7], usize);

/// The first two are the focus kinds [`any_focused_registered`] asks about.
#[derive(Clone, Copy)]
enum SlotKind {
    Focused,
    Visible,
    Selection,
    DropHover,
    Pointer,
    Scroll,
    Geometry,
}

fn focus_slot(lua: &Lua, kind: SlotKind, name: String, dirty: &DirtyFlag) -> SignalOf<bool> {
    let mut registry = crate::lua::app_data_or_default::<SlotRegistry>(lua);
    SignalOf::new(registry.0[kind as usize].entry(name).or_insert_with(|| Signal::new_focused(dirty.clone())).clone())
}

/// Writes every `has_selection` signal: true for `held`, the name of the focused field with a
/// selection, false for the rest. Values that did not move dirty nothing.
pub fn write_selection(lua: &Lua, held: Option<&str>) {
    let Some(registry) = lua.app_data_ref::<SlotRegistry>() else { return };
    for (name, signal) in &registry.0[SlotKind::Selection as usize] {
        if let Some(handle) = signal.focused_handle() {
            handle.set_changed(Value::Boolean(held == Some(name)));
        }
    }
}

/// Writes every `drop_hover` signal: true for those in `over`, the drag's hit path, false for the
/// rest, so a node removed mid-drag or a closed surface is turned off too.
pub fn write_drop_hover(lua: &Lua, over: &[Signal]) {
    let Some(registry) = lua.app_data_ref::<SlotRegistry>() else { return };
    for signal in registry.0[SlotKind::DropHover as usize].values() {
        if let Some(handle) = signal.focused_handle() {
            let on = over.iter().any(|node| node.cell_id() == signal.cell_id());
            handle.set_changed(Value::Boolean(on));
        }
    }
}

/// Every `geometry` name's cell, for `Scene::zero_unbound_geometry`.
pub(crate) fn geometry_cells(lua: &Lua) -> Vec<(CellId, Rc<RefCell<Value>>)> {
    lua.app_data_ref::<SlotRegistry>().map_or_else(Vec::new, |registry| {
        registry.0[SlotKind::Geometry as usize].values().filter_map(Signal::geometry_cell).collect()
    })
}

/// Drops each `hover`, `focused`, `focus_visible`, `has_selection`, `drop_hover`, `pointer`, `scroll` and `geometry`
/// name that only its registry holds: no retained tree binds it, no Lua value reaches it and no
/// computed or surface last read its cell, so asking again makes a fresh one. No node binds
/// `has_selection`, and a handler that asks for it by name holds nothing between runs, so its name
/// also stays while `field_targets`, the retained text fields' `focus_target`s, names it. Called after
/// a successful layout pass, never mid-evaluation: a reload's evaluated output holds the new tree's
/// signals until the pass that applies it, so state the new tree keeps survives.
/// A removed tree's handles are Lua userdata, so its names go at the first pass after Lua collects
/// them, not at the pass that removes it; when is up to the collector.
///
/// ponytail: the `field_targets` walk visits every retained node, about 1.2 ms per pass over 2,000
/// fields in a debug build, so `has_selection` names are swept only at a pass that finds more of them
/// than the last sweep kept: a gone field's name waits for the next new one, and a reader asking every
/// pass for a name no field declares pays the walk every pass. Collecting the targets during a walk
/// the pass already makes would remove both.
pub(crate) fn forget_unheld(lua: &Lua, field_targets: impl Fn() -> HashSet<String>) {
    let held = |signal: &Signal| signal.held(lua, 1);
    if let Some(mut registry) = lua.app_data_mut::<HoverRegistry>() {
        // The boolean half's `paired_rect` is the rect cell's second holder.
        registry.0.retain(|_, (over, rect)| over.held(lua, 1) || rect.held(lua, 2));
    }
    if let Some(mut registry) = lua.app_data_mut::<SlotRegistry>() {
        let selections = SlotKind::Selection as usize;
        let sweep = registry.0[selections].len() > registry.1;
        let targets = std::cell::OnceCell::new();
        for (kind, slots) in registry.0.iter_mut().enumerate() {
            slots.retain(|name, signal| {
                held(signal) || kind == selections && (!sweep || targets.get_or_init(&field_targets).contains(name))
            });
        }
        if sweep {
            registry.1 = registry.0[selections].len();
        }
    }
}

/// The cells layout measurements changed; the client turns them into one
/// follow-up pass over their readers so a binding on the measurement settles, and only one, so a
/// binding that feeds its own measurement cannot spin the loop.
#[derive(Default)]
struct LayoutChanged(Vec<CellId>);

pub(crate) fn note_layout_changed(lua: &Lua, id: CellId) {
    crate::lua::app_data_or_default::<LayoutChanged>(lua).0.push(id);
}

/// The measurement cells changed since the last take.
pub fn take_layout_changed(lua: &Lua) -> Vec<CellId> {
    lua.app_data_mut::<LayoutChanged>().map(|mut moved| std::mem::take(&mut moved.0)).unwrap_or_default()
}

pub(crate) fn layout_changed_len(lua: &Lua) -> usize {
    lua.app_data_ref::<LayoutChanged>().map_or(0, |moved| moved.0.len())
}

pub(crate) fn truncate_layout_changed(lua: &Lua, len: usize) {
    if let Some(mut moved) = lua.app_data_mut::<LayoutChanged>() {
        moved.0.truncate(len);
    }
}

/// A `delay` or `pulse` source: a Signal or capability, anything else named by its Lua type.
fn signal_source(function: &str, value: Value) -> mlua::Result<(AnyUserData, Signal)> {
    match value {
        Value::UserData(ud) if let Some(signal) = from_userdata(&ud) => Ok((ud, signal)),
        other => Err(mlua::Error::runtime(format!(
            "{function}: source must be a Signal or a `mantle` capability, got {}",
            preview_for_error(&other)
        ))),
    }
}

/// The `ms` a `delay` or a `pulse` is given, as whole milliseconds.
///
/// Bounded on what the caller actually gets rather than on the number it wrote: `0.1` clears a
/// bound written in floats and then rounds to nothing, leaving a `delay` that holds for no time
/// and a `pulse` that is never true, both of them silently.
fn parse_hold(what: &str, ms: Num) -> Result<Duration, mlua::Error> {
    let millis = ms.0;
    let rounded = millis.round() as u64;
    if !(millis > 0.0 && millis <= 60_000.0) || rounded == 0 {
        let got = crate::lua::marshal::preview_for_error(&ms.1);
        return Err(mlua::Error::runtime(format!("{what}: ms {}", out_of_range(1, 60_000, got))));
    }
    Ok(Duration::from_millis(rounded))
}

/// Registers the signal globals. `dirty` is an argument, not `app_data`: a hidden coupling failing
/// inside a config author's `state()` call is worse than threading one argument through. `set` marks
/// the same flag `new_live` returns and `RendererClient` drains.
pub fn register(lua: &Lua, dirty: DirtyFlag) -> mlua::Result<()> {
    // Before any config code runs, so every coroutine it ever creates inherits the hook.
    install_hook(lua)?;
    crate::lua::app_data_or_default::<LayoutChanged>(lua);
    super::marks::register(lua)?;
    super::image_status::register(lua)?;
    let hover_dirty = dirty.clone();
    let rect_dirty = dirty.clone();
    let focused_dirty = dirty.clone();
    let focus_visible_dirty = dirty.clone();
    let pointer_dirty = dirty.clone();
    let selection_dirty = dirty.clone();
    let drop_hover_dirty = dirty.clone();
    let scroll_dirty = dirty.clone();
    lua_fn!(
        lua,
        /// A signal of `fn` over its dependencies' values, recomputed on read. A capability that has not
        /// pushed yet reads `nil`; `fn` is skipped and the signal holds `before`. `fn` must be side-effect free
        /// and runs under the shared Lua CPU budget (ADR-0021). ponytail: `fn`'s parameters are untyped,
        /// since typing them needs an overload per arity; prefer `:map` for one source.
        /// [docs](https://anasgets111.github.io/mantle/guide/signals.html#derived-signals)
        fn computed(
            lua,
            /// Signals, capabilities or plain values, in `fn`'s argument order; a plain value reaches `fn`
            /// unchanged, as a constant: a string, number, boolean or table.
            dependencies: As<Table, Vec<Value>>,
            r#fn: fn(values: Variadic<Value>) -> Value,
            /// What the signal holds while a capability dependency has not pushed yet; `fn` is not
            /// called until then. Default `nil`.
            before: Option<Value>,
        ) -> /// Read-only.
        SignalOf<Value, AnyUserData> {
            let entries = list_entries(&dependencies.0)
                .map_err(|detail| mlua::Error::runtime(format!("computed() dependencies: {detail}")))?;
            let collected = (1..)
                .zip(entries)
                .map(|(index, dep)| match dep {
                    Value::UserData(dep) if is_signal(&dep) => Ok(dep),
                    // A hole in the list is a mistake, not a constant `nil`.
                    Value::Nil => Err(mlua::Error::runtime(format!("computed() dependency {index} is nil"))),
                    constant @ (Value::String(_)
                    | Value::Integer(_)
                    | Value::Number(_)
                    | Value::Boolean(_)
                    | Value::Table(_)) => lua.create_userdata(Signal::new_live(constant, DirtyFlag::new()).0),
                    other => Err(mlua::Error::runtime(format!(
                        "computed() dependency {index} is {}; a constant is a string, number, boolean or table",
                        crate::lua::marshal::a_type(&other)
                    ))),
                })
                .collect::<mlua::Result<Vec<_>>>()?;
            let kind = SignalKind::Computed { out: Output::new(), arity: collected.len(), site: Site::of_caller(lua) };
            let arity = collected.len();
            let ud = new_derived(lua, kind, Some(r#fn.0), collected)?;
            ud.set_nth_user_value(before_slot(arity), before.unwrap_or(Value::Nil))?;
            Ok(SignalOf::new(ud))
        }
    )?;
    lua_fn!(
        lua,
        /// `source`'s value once a new value has held for `ms`; until then, the old one (ADR-0146). A source
        /// that returns to the old value first changes nothing. A trailing debounce, or a close-hold:
        /// `visible = computed({ open, delay(open, ms) }, function(now, was) return now or was end)`.
        /// [docs](https://anasgets111.github.io/mantle/guide/signals.html#delay-hold-a-value)
        fn delay(
            lua,
            /// A signal or capability; anything else raises.
            source: SignalOf<Generic, Value>,
            /// `[1, 60000]`, rounded to whole milliseconds; outside raises.
            ms: As<Num, f64>,
        ) -> /// Read-only.
        SignalOf<Generic, AnyUserData> {
            let (source_ud, source) = signal_source("delay", source.0)?;
            let hold = parse_hold("delay", ms.0)?;
            let held = source.get_value(lua)?;
            let cell = super::next_cell_id();
            let ud = new_derived(lua, SignalKind::Delayed { hold, due: Rc::default(), cell }, None, vec![source_ud])?;
            ud.set_nth_user_value(HELD_SLOT, held)?;
            super::registry(lua, super::HELD)?.raw_set(cell.0, &ud)?;
            Ok(SignalOf::new(ud))
        }
    )?;
    lua_fn!(
        lua,
        /// `true` for `ms` after `source` changes value, else `false`; a change inside the window restarts it
        /// (ADR-0153). Fires one-shot animations: `animate = pulse(clicks, 400):map(...)` (ADR-0152). An
        /// equal plain table is no change; a payload holding a list changes on every push.
        /// [docs](https://anasgets111.github.io/mantle/guide/signals.html#pulse-mark-a-change)
        fn pulse(
            lua,
            /// A signal or capability; anything else raises.
            source: SignalOf<Value, Value>,
            /// `[1, 60000]`, rounded to whole milliseconds; outside raises. At least as long as what it drives.
            ms: As<Num, f64>,
        ) -> /// Read-only.
        SignalOf<bool, AnyUserData> {
            let (source_ud, source) = signal_source("pulse", source.0)?;
            let hold = parse_hold("pulse", ms.0)?;
            let seen = source.get_value(lua)?;
            let cell = next_cell_id();
            let ud = new_derived(lua, SignalKind::Pulse { hold, until: Rc::default(), cell }, None, vec![source_ud])?;
            ud.set_nth_user_value(HELD_SLOT, seen)?;
            super::registry(lua, super::HELD)?.raw_set(cell.0, &ud)?;
            Ok(SignalOf::new(ud))
        }
    )?;
    lua_fn!(
        lua,
        /// Named writable state that survives reloads. A changed scalar `initial` re-seeds it; a table
        /// `initial` never does (ADR-0044). `mantle set <name> <value>` and `mantle toggle <name> [value]`
        /// write it (ADR-0112): a bare toggle needs a boolean, and toggling to the held value restores `initial`.
        /// [docs](https://anasgets111.github.io/mantle/guide/signals.html#named-state)
        fn state(
            lua,
            /// Its identity: one name, one signal.
            name: String,
            /// The first value, and the signal's type for LuaLS.
            initial: Generic,
        ) -> StateSignal {
            let initial = initial.0;
            let (existing, repeated) = {
                let mut registry = crate::lua::app_data_or_default::<StateRegistry>(lua);
                (registry.0.get(&name).cloned(), !registry.1.insert(name.clone()))
            };
            if let Some((signal, seeded)) = existing {
                // Existing name wins across reload; an edited `initial` is later than `set` and
                // reseeds it (ADR-0044 decision 5 amendment). Within one evaluation, two modules
                // disagreeing would reseed on every reload, so that is refused. A table never compares
                // equal, but a table against a scalar is two shapes for one name.
                let edited = literal_was_edited(&initial, &seeded.declared) == Some(true);
                if repeated {
                    // A callback may pass any initial to fetch the signal, so the first one stays.
                    let two_literals = edited && is_comparable_literal(&seeded.declared);
                    if two_literals || matches!(initial, Value::Table(_)) != matches!(seeded.declared, Value::Table(_)) {
                        return Err(mlua::Error::runtime(format!(
                            "state(\"{name}\", ...) is declared twice in this evaluation with different initial values, {} then {}; expected one seed per name",
                            preview_for_error(&seeded.declared),
                            preview_for_error(&initial)
                        )));
                    }
                    return Ok(StateSignal(signal));
                }
                if edited {
                    signal.reseed(initial.clone()).map_err(|err| {
                        mlua::Error::runtime(format!(
                            "state(\"{name}\", ...) refused its new initial value at the marshalling boundary: {err}"
                        ))
                    })?;
                }
                // Also a table, which re-seeds nothing but is what a reset or toggle returns to.
                let seed = Seed::new(lua, initial)?;
                crate::lua::app_data_or_default::<StateRegistry>(lua).0.insert(name, (signal.clone(), seed));
                return Ok(StateSignal(signal));
            }
            let seed = Seed::new(lua, initial.clone())?;
            let signal = Signal::new_state(initial, dirty.clone()).map_err(|err| {
                mlua::Error::runtime(format!(
                    "state(\"{name}\", ...) refused its initial value at the marshalling boundary: {err}"
                ))
            })?;
            crate::lua::app_data_or_default::<StateRegistry>(lua).0.insert(name, (signal.clone(), seed));
            Ok(StateSignal(signal))
        }
    )?;
    lua_fn!(
        lua,
        /// Whether the pointer is inside the node whose `hover` is bound to this signal; `false` until it is
        /// (ADR-0062). One name, one signal, across reloads. Read-only.
        /// [docs](https://anasgets111.github.io/mantle/guide/input.html#hover)
        fn hover(lua, name: String) -> SignalOf<bool> {
            Ok(SignalOf::new(hover_slot(lua, &hover_dirty, name)?.0))
        }
    )?;
    lua_fn!(
        lua,
        /// Whether the node whose `focused` is bound to this signal, or a node inside it, holds keyboard
        /// control focus, however it got there; `false` until it does. Not `focus_target(name)`, which moves
        /// focus. One name, one signal, across reloads. Read-only.
        /// [docs](https://anasgets111.github.io/mantle/guide/input.html#keyboard-controls-and-accessibility)
        fn focused(lua, name: String) -> SignalOf<bool> {
            Ok(focus_slot(lua, SlotKind::Focused, name, &focused_dirty))
        }
    )?;
    lua_fn!(
        lua,
        /// Whether the node whose `focus_visible` is bound to this signal, or a node inside it, holds control
        /// focus that the engine draws its outline for (CSS `:focus-visible`): moved by Tab, Shift+Tab or an
        /// assistive-technology action, hidden by a press. Still true with `focus_ring = false`. One name, one
        /// signal, across reloads. Read-only.
        /// [docs](https://anasgets111.github.io/mantle/guide/input.html#keyboard-controls-and-accessibility)
        fn focus_visible(lua, name: String) -> SignalOf<bool> {
            Ok(focus_slot(lua, SlotKind::Visible, name, &focus_visible_dirty))
        }
    )?;
    lua_fn!(
        lua,
        /// Whether a drag from another app, carrying files or text, is over the node whose `drop_hover` is bound
        /// to this signal or one of its children; `false` until it is. One name, one signal, across reloads.
        /// Read-only.
        /// [docs](https://anasgets111.github.io/mantle/guide/input.html#drag-and-drop)
        fn drop_hover(lua, name: String) -> SignalOf<bool> {
            Ok(focus_slot(lua, SlotKind::DropHover, name, &drop_hover_dirty))
        }
    )?;
    lua_fn!(
        lua,
        /// Whether the plain `textfield` whose `focus_target` is `name` holds the keyboard and has text selected;
        /// `false` until it does. One name, one signal, across reloads. Read-only.
        /// [docs](https://anasgets111.github.io/mantle/guide/input.html#text-fields)
        fn has_selection(lua, name: String) -> SignalOf<bool> {
            Ok(focus_slot(lua, SlotKind::Selection, name, &selection_dirty))
        }
    )?;
    lua_fn!(
        lua,
        /// Where the pointer is on the node whose `pointer` is bound to this signal: `{ x, y }` in logical pixels
        /// from its top-left corner while the pointer is over the node or its children, `nil` otherwise. The
        /// engine writes it on pointer motion, and only while something reads it. One name, one signal, across reloads. Read-only.
        /// [docs](https://anasgets111.github.io/mantle/guide/input.html#pointer-position)
        fn pointer(lua, name: String) -> SignalOf<Option<crate::geometry::LogicalPoint>> {
            let mut registry = crate::lua::app_data_or_default::<SlotRegistry>(lua);
            let signal = registry.0[SlotKind::Pointer as usize].entry(name).or_insert_with(|| Signal::new_pointer(pointer_dirty.clone()));
            Ok(SignalOf::new(signal.clone()))
        }
    )?;
    lua_fn!(
        lua,
        /// The absolute rect of `hover(name)`'s node, in its surface's logical coordinates, for a `popup`'s
        /// `anchor_rect`. `1x1` at the origin before the first hover; keeps the last rect after the pointer
        /// leaves.
        /// [docs](https://anasgets111.github.io/mantle/guide/input.html#hover)
        fn hover_rect(
            lua,
            /// The `hover` slot. Reading this does not register a region.
            name: String,
        ) -> SignalOf<LogicalRect> {
            Ok(SignalOf::new(hover_slot(lua, &rect_dirty, name)?.1))
        }
    )?;
    lua_fn!(
        lua,
        /// The absolute rect of the node whose `geometry` is bound to this signal, in its surface's logical
        /// coordinates (the space of `on_click` and `hover_rect`); layout writes it (ADR-0147). Zero before
        /// the first layout and once the node is removed. A change earns one follow-up pass, so a binding feeding its own measurement cannot loop.
        /// Readers lag a tween on a layout property until every layout tween in that surface settles.
        /// [docs](https://anasgets111.github.io/mantle/guide/signals.html#geometry-read-a-nodes-laid-out-rect)
        fn geometry(
            lua,
            /// One name, one signal, across reloads.
            name: String,
        ) -> SignalOf<LogicalRect> {
            let existing = crate::lua::app_data_or_default::<SlotRegistry>(lua).0[SlotKind::Geometry as usize].get(&name).cloned();
            if let Some(signal) = existing {
                return Ok(SignalOf::new(signal));
            }
            let zero = rect_table(lua, LogicalRect::default())?;
            let signal = Signal(SignalKind::Geometry(next_cell_id(), Rc::new(RefCell::new(Value::Table(zero)))));
            crate::lua::app_data_or_default::<SlotRegistry>(lua).0[SlotKind::Geometry as usize].insert(name, signal.clone());
            Ok(SignalOf::new(signal))
        }
    )?;
    lua_fn!(
        lua,
        /// A viewport's scroll offset along its main axis, in logical pixels from the top or left. The wheel
        /// writes it and layout clamps it (ADR-0069); Lua asks for moves with `:reveal`, `:scroll_to` and `:scroll_by`.
        /// [docs](https://anasgets111.github.io/mantle/guide/input.html#scroll)
        fn scroll(
            lua,
            /// Bind the result as a `row`, `column` or `list`'s `scroll`. One name, one signal, across reloads.
            name: String,
        ) -> ScrollSignal {
            Ok(ScrollSignal(
                crate::lua::app_data_or_default::<SlotRegistry>(lua).0[SlotKind::Scroll as usize]
                    .entry(name)
                    .or_insert_with(|| Signal::new_scroll(scroll_dirty.clone()))
                    .clone(),
            ))
        }
    )
}

/// What `state` returns: a [`Signal`] whose `set` works. LuaLS spells the family as classes over a
/// generic `T` that no Rust signature carries (`signals.lua`'s header holds `Signal<T>`), so these
/// class blocks are written here, beside the type.
pub(crate) struct StateSignal(Signal);

impl IntoLua for StateSignal {
    fn into_lua(self, lua: &Lua) -> mlua::Result<Value> {
        self.0.into_lua(lua)
    }
}

impl LuaType for StateSignal {
    fn lua() -> String {
        "StateSignal<T>".to_string()
    }
    const GENERIC: bool = true;
    #[cfg(test)]
    fn classes(out: &mut Vec<String>) {
        out.push(
            r#"---@class StateSignal<T>: Signal<T>, userdata
---What `state` returns: the only signal Lua writes.
---@field set fun(self: StateSignal<T>, value: T) Stores `value` and re-resolves its readers. Raises on NaN, infinity, an integer past ±(2^53−1) or a string over 64 KiB; tables are not checked. Types are checked by LuaLS only.
---@field on_change fun(self: StateSignal<T>, fn: fun(current: T, previous: T)) Runs `fn` after a write that changes the value, from Lua or `mantle set`/`toggle`, before the next layout pass; not on declaration or reload (ADR-0288). `fn` may act and write state; a write it makes runs handlers in turn, up to 8 rounds. Each runs under the CPU budget; a raise is logged and the value kept. Cleared before each evaluation.
"#
            .to_string(),
        );
    }
}

/// What `scroll` returns: a [`Signal`] whose `reveal`, `scroll_to` and `scroll_by` work; see [`StateSignal`] for why its class
/// is written here.
pub(crate) struct ScrollSignal(Signal);

impl IntoLua for ScrollSignal {
    fn into_lua(self, lua: &Lua) -> mlua::Result<Value> {
        self.0.into_lua(lua)
    }
}

impl LuaType for ScrollSignal {
    fn lua() -> String {
        "ScrollSignal".to_string()
    }
    #[cfg(test)]
    fn classes(out: &mut Vec<String>) {
        out.push(
            r#"---@class ScrollSignal: Signal<number>, userdata
---What `scroll` returns.
---@field reveal fun(self: ScrollSignal, index: integer) On the next pass, scrolls the least distance that shows the viewport's `index`-th visible child (1-based; a `list`'s items in source order), then the wheel takes over (ADR-0112). An index with no child does nothing; below 1 raises.
---@field scroll_to fun(self: ScrollSignal, offset: number) On the next pass, moves to `offset` pixels, clamped to `[0, content − viewport]`; eased under `animate.scroll`, at once without it. NaN and infinity raise.
---@field scroll_by fun(self: ScrollSignal, delta: number) Like `scroll_to`, but adds `delta` to where the offset is headed, as a wheel notch does, so calls during an eased run add up. NaN and infinity raise.
"#
            .to_string(),
        );
    }
}

/// Name-keyed hover slot: boolean from `hover(name)`, rect from `hover_rect(name)`
/// (ADR-0062 decision 2).
/// Either global creates the pair, and reloads share it. No marshalling: pointer handler owns both
/// values, not Lua.
fn hover_slot(lua: &Lua, dirty: &DirtyFlag, name: String) -> mlua::Result<(Signal, Signal)> {
    let existing = crate::lua::app_data_or_default::<HoverRegistry>(lua).0.get(&name).cloned();
    if let Some(slot) = existing {
        return Ok(slot);
    }
    // Pre-pointer `hover_rect(name)`: a real 1x1 origin table. Non-zero because zero `anchor_rect`
    // is rejected; `visible = hover(name)` stays false, so a tooltip waits invisibly at origin
    // until the pointer event supplies the real rect.
    let unhovered = rect_table(lua, LogicalRect { x: 0.0, y: 0.0, width: 1.0, height: 1.0 })?;
    let slot = Signal::new_hover(dirty.clone(), Value::Table(unhovered));
    crate::lua::app_data_or_default::<HoverRegistry>(lua).0.insert(name, slot.clone());
    Ok(slot)
}

#[cfg(test)]
mod tests {
    use super::super::tests::lua_with_state;
    use super::*;

    #[test]
    fn hover_hands_the_same_name_the_same_signal_so_an_in_place_reload_keeps_it_open() {
        // Name is identity across reload (ADR-0044 decision 5, ADR-0062 decision 2), so the signal
        // is reused, not reset false. Check storage, not userdata `==`, which compares identity.
        let (lua, _dirty) = lua_with_state();
        lua.load(r#"first = hover("volume") second = hover("volume") other = hover("battery")"#).exec().unwrap();

        let first: mlua::AnyUserData = lua.globals().get("first").unwrap();
        from_userdata(&first).unwrap().hover_handle().unwrap().set(Value::Boolean(true));

        assert!(lua.load("return second:get()").eval::<bool>().unwrap(), "one name is one slot");
        assert!(!lua.load("return other:get()").eval::<bool>().unwrap(), "a different name is a different slot");
    }

    /// Each registry keeps a name something holds, either hover half included, and lets the rest go.
    #[test]
    fn forget_unheld_drops_every_name_only_its_registry_holds() {
        let (lua, _dirty) = lua_with_state();
        // Hover's names, then each slot kind's in `SlotKind` order.
        let names = |lua: &Lua| {
            let slots = lua.app_data_ref::<SlotRegistry>().map(|r| r.0.each_ref().map(HashMap::len));
            (lua.app_data_ref::<HoverRegistry>().map_or(0, |r| r.0.len()), slots.unwrap_or_default())
        };
        let sweep = |lua: &Lua| {
            lua.gc_collect().unwrap();
            forget_unheld(lua, HashSet::new);
            names(lua)
        };
        lua.load(
            r#"held = { hover_rect("rect") }
            for _, f in ipairs { hover, focused, focus_visible, has_selection, pointer, scroll, geometry } do
                for i = 1, 1000 do f("x" .. i) end
                held[#held + 1] = f("kept")
            end"#,
        )
        .exec()
        .unwrap();
        assert_eq!(sweep(&lua), (2, [1, 1, 1, 0, 1, 1, 1]), "held names stay");
        lua.load("held = nil").exec().unwrap();
        assert_eq!(
            sweep(&lua),
            (0, [0, 0, 1, 0, 0, 0, 0]),
            "has_selection waits for a name the last sweep did not keep"
        );
        lua.load(r#"has_selection("new")"#).exec().unwrap();
        assert_eq!(sweep(&lua), (0, [0; 7]));
        lua.load(
            r#"reads = {}
            for i = 1, 1000 do
                reads[i] = computed({ state("k", 0) }, function() return hover("x" .. i):get() end)
                reads[i]:get()
            end"#,
        )
        .exec()
        .unwrap();
        assert_eq!(sweep(&lua).0, 1000, "a computed that read a name by its cell keeps it");
        lua.load("reads = nil").exec().unwrap();
        assert_eq!(sweep(&lua).0, 0, "a collected computed takes its reads with it");
        super::super::tracking::begin_instance_resolve(&lua, "bar");
        lua.load(r#"hover("y"):get()"#).exec().unwrap();
        super::super::tracking::end_instance_resolve(&lua);
        assert_eq!(sweep(&lua).0, 1, "a surface that read the cell keeps it");
        super::super::tracking::forget_instance(&lua, "bar");
        assert_eq!(sweep(&lua).0, 0);
    }

    #[test]
    fn focus_visible_is_its_own_slot_per_name_that_starts_false() {
        let (lua, _dirty) = lua_with_state();
        lua.load(r#"p = pointer("x") s = scroll("x") g = geometry("x")"#).exec().unwrap();
        assert!(!any_focused_registered(&lua) && any_pointer_registered(&lua), "a pointer is not a focus kind");
        let (lua, _dirty) = lua_with_state();
        lua.load(r#"a = focus_visible("x") b = focus_visible("x") c = focused("x") d = has_selection("x")"#)
            .exec()
            .unwrap();
        assert!(any_focused_registered(&lua) && !any_pointer_registered(&lua));
        let a: mlua::AnyUserData = lua.globals().get("a").unwrap();
        from_userdata(&a).unwrap().focused_handle().unwrap().set(Value::Boolean(true));
        assert!(lua.load("return b:get()").eval::<bool>().unwrap(), "one name is one slot");
        assert!(!lua.load("return c:get()").eval::<bool>().unwrap(), "not shared with focused");
        assert!(lua.load(r#"focus_visible("x"):set(true)"#).exec().is_err(), "config cannot write it");
        assert!(!lua.load("return d:get()").eval::<bool>().unwrap(), "not shared with has_selection");
        write_selection(&lua, Some("x"));
        assert!(lua.load("return d:get()").eval::<bool>().unwrap());
        assert!(
            lua.load("return b:get()").eval::<bool>().unwrap() && !lua.load("return c:get()").eval::<bool>().unwrap()
        );
        write_selection(&lua, None);
        assert!(!lua.load("return d:get()").eval::<bool>().unwrap());
        assert!(lua.load(r#"has_selection("x"):set(true)"#).exec().is_err(), "config cannot write it");
    }

    #[test]
    fn hover_rect_reads_a_real_non_zero_rect_before_anything_has_been_hovered() {
        // Live-session bug: nil rect means absent (ADR-0044 decision 1 amendment), while tooltip
        // `anchor_rect` must be non-zero, so from the first frame each capability push made
        // every resolve refuse the popup until something hovered.
        let (lua, _dirty) = lua_with_state();
        let rect: mlua::Table = lua.load(r#"return hover_rect("volume"):get()"#).eval().unwrap();

        assert!(rect.get::<f32>("width").unwrap() > 0.0, "a zero-width anchor_rect is refused by the protocol");
        assert!(rect.get::<f32>("height").unwrap() > 0.0, "and so is a zero-height one");
        assert_eq!(rect.get::<f32>("x").unwrap(), 0.0);
        assert_eq!(rect.get::<f32>("y").unwrap(), 0.0);
    }

    #[test]
    fn an_unedited_literal_keeps_the_live_value() {
        // Reload keeps the user's last click; tables are never compared and `0 == 0.0`, so neither counts as an edit.
        let (lua, _dirty) = lua_with_state();
        for (first, again, case) in [
            ("0", "0", "the same literal"),
            ("{ x = 0 }", "{ x = 0 }", "a table literal"),
            ("0", "0.0", "an integer rewritten as a float"),
        ] {
            let result: i64 = lua
                .load(format!(r#"state("{case}", {first}):set(5) return state("{case}", {again}):get()"#))
                .eval()
                .unwrap();
            assert_eq!(result, 5, "{case}: an unedited literal must keep the current value, not reset");
        }
    }

    #[test]
    fn a_changed_initial_re_seeds_the_signal_and_marks_dirty() {
        // D5 amendment: changed literal is a later write than `set`; this is the wallpaper path.
        let (lua, dirty) = lua_with_state();
        lua.load(r#"state("open", 0):set(5)"#).exec().unwrap();
        begin_evaluation(&lua);
        let result: i64 = lua.load(r#"return state("open", 99):get()"#).eval().unwrap();
        assert_eq!(result, 99, "an edited literal must win over the value `:set()` left behind");
        assert!(dirty.take(), "a re-seed must mark the scene dirty, or nothing repaints from it");
    }

    #[test]
    fn re_seeding_twice_from_the_same_edited_literal_only_happens_once() {
        // Remember the new literal; the old one would re-seed every later evaluation and clobber
        // `set` forever.
        let (lua, _dirty) = lua_with_state();
        lua.load(r#"state("open", 0)"#).exec().unwrap();
        for _ in 0..2 {
            begin_evaluation(&lua);
            lua.load(r#"state("open", 99):set(7)"#).exec().unwrap();
        }
        let result: i64 = lua.load(r#"return state("open", 99):get()"#).eval().unwrap();
        assert_eq!(result, 7, "the second evaluation of an already-adopted literal is not another edit");
    }

    #[test]
    fn a_table_initial_edited_to_a_scalar_re_seeds_the_signal() {
        let (lua, _dirty) = lua_with_state();
        lua.load(r#"state("x", {})"#).exec().unwrap();
        begin_evaluation(&lua);
        // Declared twice, as two modules would: the same scalar is one seed, not a conflict.
        let value: Value = lua.load(r#"state("x", "") return state("x", ""):get()"#).eval().unwrap();
        assert_eq!(value.as_string().expect("the scalar replaces the table").as_bytes(), b"");
        begin_evaluation(&lua);
        let kept: i64 = lua.load(r#"state("x", ""):set(5) return state("x", ""):get()"#).eval().unwrap();
        assert_eq!(kept, 5, "the adopted scalar is not another edit");
    }

    #[test]
    fn a_function_and_a_scalar_initial_in_one_evaluation_keep_the_first_in_either_order() {
        for (first, second) in [("print", "nil"), ("print", "1"), ("nil", "print"), ("1", "print")] {
            let (lua, _dirty) = lua_with_state();
            let kept = format!(r#"state("x", {first}) return state("x", {second}):get() == {first}"#);
            assert!(lua.load(&kept).eval::<bool>().unwrap(), "{first} then {second}");
        }
        for (first, second) in [("1", "2"), ("{}", "1"), ("1", "{}")] {
            let (lua, _dirty) = lua_with_state();
            let err = lua.load(format!(r#"state("x", {first}) state("x", {second})"#)).exec().unwrap_err();
            assert!(err.to_string().contains("declared twice"), "{first} then {second}: {err}");
        }
    }

    fn reset_state(lua: &Lua, global: &str) {
        reset(lua, &reset_target(&lua.globals().get(global).unwrap()).unwrap());
    }

    #[test]
    fn a_reset_returns_to_the_latest_table_initial_while_the_live_value_stays() {
        let (lua, _dirty) = lua_with_state();
        lua.load(r#"state("f", { k = "all" }) state("n", 0)"#).exec().unwrap();
        begin_evaluation(&lua);
        lua.load(r#"f = state("f", { k = "apps" }) state("f", {}) n = state("n", {}) state("n", {})"#).exec().unwrap();
        let k = || lua.load("return f:get().k").eval::<String>().unwrap();
        assert_eq!(k(), "all", "a table initial never re-seeds");
        assert_eq!(lua.load("return n:get()").eval::<i64>().unwrap(), 0);
        reset_state(&lua, "f");
        assert_eq!(k(), "apps", "the evaluation's first initial, not a later placeholder");
    }

    #[test]
    fn a_failed_evaluation_puts_back_the_seeds_and_values_it_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shell.lua");
        let loader = crate::lua::Loader::new(DirtyFlag::new(), dir.path()).unwrap();
        let evaluates = |source: &str| {
            std::fs::write(&path, source).unwrap();
            crate::lua::surfaces::evaluate_and_specs(&loader, &path).is_ok()
        };
        assert!(evaluates(r#"f = state("f", { k = "all" }) n = state("n", {}) n:set({ 7 }) return {}"#));
        assert!(!evaluates(r#"state("n", "") error("broken")"#));
        // As a callback of the scene still up does, with a placeholder initial.
        loader.lua().load(r#"state("f", {}):set({ k = "apps" })"#).exec().unwrap();
        reset_state(loader.lua(), "f");
        let left: (Option<String>, Option<i64>) = loader.lua().load("return f:get().k, n:get()[1]").eval().unwrap();
        assert_eq!(left, (Some("all".to_string()), Some(7)));
    }

    #[test]
    fn a_reset_and_a_toggle_restore_a_table_initial_changed_in_place() {
        let (lua, _dirty) = lua_with_state();
        lua.load(
            r#"NONE = { ids = {}, run = print }
            NONE.me = NONE
            p = state("p", NONE)
            -- Declared again around the edit, as a callback fetching the state by name does.
            function edit()
                local t = state("p", NONE):get()
                t[1], t.ids[1] = 1, 1
                state("p", NONE):set(t)
            end"#,
        )
        .exec()
        .unwrap();
        promote_states(&lua);
        let restored = "local t = p:get() return #t == 0 and #t.ids == 0 and t.run == print and t.me == t";
        // Twice, so what a reset hands out is not the kept initial.
        for _ in 0..2 {
            lua.load("edit()").exec().unwrap();
            reset_state(&lua, "p");
            assert!(lua.load(restored).eval::<bool>().unwrap());
        }
        for _ in 0..2 {
            lua.load("edit() p:set('on')").exec().unwrap();
            let write = shared::StateWrite::ToggleTo(serde_json::json!("on"));
            write_state(&lua, &shared::SetState { name: "p".into(), write }).unwrap();
            assert!(lua.load(restored).eval::<bool>().unwrap());
        }
        // An initial nothing changed comes back itself, so a config may compare against it.
        lua.load("EMPTY = {} e = state('e', EMPTY) e:set('x')").exec().unwrap();
        reset_state(&lua, "e");
        assert!(lua.load("return e:get() == EMPTY").eval::<bool>().unwrap());
    }

    /// ADR-0112: keybind writes target config state; refuse missing names and non-boolean toggles.
    #[test]
    fn a_control_clients_write_reaches_a_declared_state_and_is_refused_otherwise() {
        let (lua, dirty) = lua_with_state();
        lua.load(r#"OPEN = state("launcher_open", false); KIND = state("panel_kind", "none")"#).exec().unwrap();
        promote_states(&lua);
        dirty.take();

        write_state(&lua, &shared::SetState { name: "launcher_open".into(), write: shared::StateWrite::Toggle })
            .unwrap();
        assert!(dirty.take(), "a write from outside re-resolves the scene like any other");
        assert!(lua.load("return OPEN:get()").eval::<bool>().unwrap());

        let set = shared::StateWrite::Set(serde_json::json!("notifications"));
        write_state(&lua, &shared::SetState { name: "panel_kind".into(), write: set }).unwrap();
        assert_eq!(lua.load("return KIND:get()").eval::<String>().unwrap(), "notifications");
        dirty.take();

        let missing = write_state(&lua, &shared::SetState { name: "nope".into(), write: shared::StateWrite::Toggle });
        assert!(missing.unwrap_err().contains("declares no state"));
        let not_bool =
            write_state(&lua, &shared::SetState { name: "panel_kind".into(), write: shared::StateWrite::Toggle });
        assert!(not_bool.unwrap_err().contains("only a boolean toggles"));
        assert!(!dirty.take(), "a refused write changes nothing");

        // `toggle <name> <value>`: to the value, then back to the declared initial.
        let to_launcher = || shared::StateWrite::ToggleTo(serde_json::json!("launcher"));
        write_state(&lua, &shared::SetState { name: "panel_kind".into(), write: to_launcher() }).unwrap();
        assert_eq!(lua.load("return KIND:get()").eval::<String>().unwrap(), "launcher");
        write_state(&lua, &shared::SetState { name: "panel_kind".into(), write: to_launcher() }).unwrap();
        assert_eq!(lua.load("return KIND:get()").eval::<String>().unwrap(), "none", "already it: back to the initial");
        assert!(dirty.take());

        // A reload that no longer declares the name refuses it, though the VM still holds its value.
        begin_evaluation(&lua);
        lua.load(r#"state("launcher_open", false)"#).exec().unwrap();
        promote_states(&lua);
        let removed =
            write_state(&lua, &shared::SetState { name: "panel_kind".into(), write: shared::StateWrite::Toggle });
        assert!(removed.unwrap_err().contains("declares no state"));
    }

    /// A bare `mantle set` lists the names the shell on screen declared, with values `set` reads back.
    #[test]
    fn the_listing_is_the_applied_evaluations_states_with_their_current_values() {
        let (lua, _dirty) = lua_with_state();
        assert!(declared_states(&lua).is_empty(), "nothing declared lists nothing");
        lua.load(r#"state("open", false):set(true) state("kind", "true") state("tags", { "a" }) state("fn", print)"#)
            .exec()
            .unwrap();
        lua.load("local t = { 'x' } for _ = 1, 40 do t = { t, t } end state('dag', t)").exec().unwrap();
        promote_states(&lua);
        let listed = declared_states(&lua);
        // A string stays quoted, so `mantle set kind '"true"'` restores a string and not a boolean;
        // a function has no JSON, so its name stands alone.
        assert_eq!(listed, ["dag", "fn", "kind\t\"true\"", "open\ttrue", "tags\t[\"a\"]"]);

        // A reload that raises part-way is never promoted: the scene on screen, and its names, stay.
        begin_evaluation(&lua);
        lua.load(r#"state("open", false)"#).exec().unwrap();
        assert_eq!(declared_states(&lua), listed);
        promote_states(&lua);
        assert_eq!(declared_states(&lua), ["open\ttrue"], "a dropped name goes");
    }
}
