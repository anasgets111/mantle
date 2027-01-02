//! `action(name, fn)`: the config's answer to `mantle call <name>` (ADR-0197).
//!
//! The outward direction of [`capability`](super::capability), and the only way anything outside
//! this process runs config code with an effect. A keybind writes a `state` when it wants the shell
//! to *look* different and calls an action when it wants the shell to *do* something; rendering may
//! not have effects, so a `state` write could never stop a recording.
//!
//! `name` is one opaque string. `"rec.toggle"` groups for a reader the way a Lua module path does,
//! and nothing splits it, so an action may contain any character its config wrote and no delimiter
//! rule can surprise anyone.
//!
//! Registrations last until a reload is applied. They are closures over that evaluation's locals, so a
//! handler kept past a reload would call yesterday's code over yesterday's captures -- the reason
//! `capability::CapabilityHandle`'s `on_change` handlers are cleared the same way (ADR-0115).

use std::collections::HashMap;

use mlua::{Function, Lua, MultiValue, Value, Variadic};

use super::signal::CpuBudget;

/// Most an action may answer with. Far below `framing::MAX_FRAME_LEN`, which a larger answer would
/// breach on the way out -- and a frame that cannot be written takes the Renderer's socket with it,
/// so one config's oversized return would cost the whole connection rather than its own call. A
/// megabyte is already past what `mantle call` can usefully print.
const MAX_ANSWER_BYTES: usize = 1024 * 1024;

/// `value` as the JSON an answer carries, refused past [`MAX_ANSWER_BYTES`].
fn answer(lua: &Lua, value: Value) -> Result<serde_json::Value, String> {
    let json = super::json::to_json_within(lua, value, Default::default(), MAX_ANSWER_BYTES)?;
    // The walk counts only what strings hold; quotes, escapes and numbers show here.
    if json.to_string().len() > MAX_ANSWER_BYTES { Err(super::json::over_limit(MAX_ANSWER_BYTES)) } else { Ok(json) }
}

/// Every `action(name, fn)` this evaluation declared. In `app_data` beside the other registries, so
/// ADR-0044 decision 4's persistent VM holds it and a replaced Renderer starts empty.
#[derive(Default)]
struct ActionRegistry(Actions);

pub fn register(lua: &Lua) -> mlua::Result<()> {
    super::luacats::lua_fn!(
        lua,
        /// Declares what `mantle call <name> [args...]` runs (ADR-0197). Each argument arrives JSON-decoded,
        /// or as a string when it is not JSON. The return prints as JSON (≤ 1 MiB), a string bare and `nil`
        /// as nothing; a raise or an unconvertible return fails the call. Runs under the Lua CPU budget.
        /// A reload clears all actions, so declare at the top level.
        /// [docs](https://anasgets111.github.io/mantle/guide/scripting.html#action)
        fn action(
            lua,
            /// Non-empty and unique per evaluation, else raises. Opaque: nothing splits on `.`.
            name: String,
            handler: fn(args: Variadic<Value>) -> Option<Value>,
        ) {
            if name.is_empty() {
                return Err(mlua::Error::runtime("action() needs a name; `mantle call` has nothing to ask for"));
            }
            let mut registry = super::app_data_or_default::<ActionRegistry>(lua);
            // Refused rather than replaced: two modules claiming one name is a collision the config
            // author has to see, and silently keeping the last would make which one wins depend on
            // `require` order.
            if registry.0.contains_key(&name) {
                return Err(mlua::Error::runtime(format!(
                    "action({name:?}) was already declared this evaluation; two of them cannot share a name"
                )));
            }
            registry.0.insert(name, handler);
            Ok(())
        }
    )
}

/// Runs `name`'s handler, or says why it could not. Never raises: a config's mistake is this
/// caller's answer, not a dead frame.
pub fn dispatch(lua: &Lua, name: &str, arguments: &[serde_json::Value]) -> shared::CallOutcome {
    let Some(handler) = lua.app_data_ref::<ActionRegistry>().and_then(|registry| registry.0.get(name).cloned()) else {
        return shared::CallOutcome::Failed(format!("this config declares no action({name:?})"));
    };
    let mut args = Vec::with_capacity(arguments.len());
    for (index, argument) in arguments.iter().enumerate() {
        match super::json::to_lua(lua, argument) {
            Ok(value) => args.push(value),
            Err(err) => {
                return shared::CallOutcome::Failed(format!("argument {} does not convert to Lua: {err}", index + 1));
            }
        }
    }
    // The cap a capability's `on_change` handler runs under: a spinning handler must not take the frame.
    match CpuBudget::call::<_, Value>(lua, &handler, MultiValue::from_vec(args)) {
        // `nil` and no return at all are the same value: Lua cannot tell them apart.
        Ok(value) => match answer(lua, value) {
            Ok(json) => shared::CallOutcome::Returned(json),
            Err(err) => shared::CallOutcome::Failed(format!("what it returned does not convert to JSON: {err}")),
        },
        Err(err) => shared::CallOutcome::Failed(crate::lua::describe(&err)),
    }
}

/// Every declared name, sorted, for a bare `mantle call`.
pub fn names(lua: &Lua) -> serde_json::Value {
    let mut names: Vec<String> =
        lua.app_data_ref::<ActionRegistry>().map(|registry| registry.0.keys().cloned().collect()).unwrap_or_default();
    names.sort_unstable();
    serde_json::json!(names)
}

/// Every handler, by name.
pub type Actions = HashMap<String, Function>;

/// Takes the declared actions out before an evaluation, which declares its own.
pub fn set_aside(lua: &Lua) -> Actions {
    std::mem::take(&mut super::app_data_or_default::<ActionRegistry>(lua).0)
}

/// The reload failed: its actions go and `aside` answers again.
pub fn put_back(lua: &Lua, aside: Actions) {
    super::app_data_or_default::<ActionRegistry>(lua).0 = aside;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lua::tests::lua_registered;

    fn failure(outcome: shared::CallOutcome) -> String {
        match outcome {
            shared::CallOutcome::Failed(why) => why,
            shared::CallOutcome::Returned(value) => panic!("expected a failure, got {value}"),
        }
    }

    #[test]
    fn arguments_arrive_in_order_and_the_answer_may_be_any_json() {
        let lua = lua_registered(register);
        lua.load(r#"action("sum", function(a, b) return { total = a + b } end)"#).exec().unwrap();
        let outcome = dispatch(&lua, "sum", &[serde_json::json!(2), serde_json::json!(3)]);
        assert_eq!(outcome, shared::CallOutcome::Returned(serde_json::json!({ "total": 5 })));
    }

    #[test]
    fn an_answer_past_the_size_limit_fails_that_call_rather_than_the_connection() {
        let lua = lua_registered(register);
        // A frame over `framing::MAX_FRAME_LEN` cannot be written, and the writer treats a failed
        // write as a dead socket. One config's runaway return must not cost the connection.
        //
        // Built at registration, not in the handler: `string.rep` of a megabyte inside the call
        // spends the CPU budget first, so the test would prove that cap rather than this one.
        // A handler returning something it already held is also the case worth guarding.
        lua.load(format!(
            r#"local big = string.rep("x", {}) action("big", function() return big end)"#,
            MAX_ANSWER_BYTES + 1
        ))
        .exec()
        .unwrap();
        // One string in many slots, and one under the limit whose escapes take it past.
        lua.load(
            r#"
            local shared, slots = string.rep("x", 4096), {}
            for i = 1, 1000 do slots[i] = shared end
            action("slots", function() return slots end)
            local escaped = string.rep("\n", 700000)
            action("escaped", function() return escaped end)
            "#,
        )
        .exec()
        .unwrap();
        for name in ["big", "slots", "escaped"] {
            let why = failure(dispatch(&lua, name, &[]));
            assert!(why.contains("limit"), "{name}: {why}");
        }
    }
}
