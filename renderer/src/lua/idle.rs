//! `mantle.idle`: idle-notify thresholds and the logind inhibit pair (ADR-0032).
//!
//! It has readable state so a config can show whether anything holds the session awake (ADR-0141).
//! `mantle.idle` is a `Capability`'s read half (`get`, `map`, `on_change`, hydrated by
//! `StateSnapshot`) wrapped in userdata that adds `register_threshold`, whose two callbacks cannot
//! cross the wire, and the cancel and inhibit methods.
//! No actions: `register` needs those callbacks, and `forget_thresholds` is the reload path's.
//!
//! The Supervisor creates one Wayland listener per duration and fans events out
//! (`hardware::idle::register_threshold_entry`). `shared::IdleEvent` names the duration, not the
//! registration: two `register_threshold(300, ...)` calls make one listener and two local entries,
//! both run by the same event.
//!
//! `register_threshold` answers with a handle for `cancel_threshold` (ADR-0232). The handle is
//! local: the Supervisor counts one fan-out entry per generation per duration, so `cancel` reaches
//! it only when the last callback at that duration goes.
//!
//! Before each `shell.lua` evaluation, the client sets local thresholds aside
//! ([`IdleRegistry::set_aside`]); otherwise an in-place reload (ADR-0047) stacks callbacks on the
//! same VM, so the tenth reload of a screen-dimming config dims ten times. That also sends
//! `forget_thresholds`, so the Supervisor's fan-out entries go with the callbacks they fed
//! (ADR-0158). What remains is the new tree's registrations, sent behind it on the same socket. The
//! listener itself stays: a reload re-registers the same durations, and a recreated one restarts
//! its timer and fires `idled` again (ADR-0159). Only reaping the generation destroys it. When the
//! evaluation fails, the client puts them back.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use mlua::{Function, UserData, UserDataMethods};
use shared::debug;

use crate::lua::call_logged;
use crate::lua::capability::Capability;
use crate::lua::location::LocatedMethods;
use crate::lua::marshal::out_of_range;

/// The longest threshold ext-idle-notify's u32 millisecond timeout holds.
const MAX_THRESHOLD_SEC: u64 = u32::MAX as u64 / 1000;

/// Callbacks left by one `register_threshold` call, under the handle that cancels them.
struct Threshold {
    id: u64,
    on_idle: Function,
    on_resume: Function,
}

/// Threshold callbacks and queued `"idle"` commands. `Rc<RefCell<_>>` is correct because this and
/// the Lua VM stay on the Wayland dispatch thread, as `lua::process` documents.
#[derive(Clone)]
pub struct IdleRegistry {
    inner: Rc<RefCell<Inner>>,
    /// Wrapped `mantle.idle` read half, hydrated by `StateSnapshot` like other capabilities.
    state: Capability,
}

struct Inner {
    /// Keyed by seconds, the only field `shared::IdleEvent` carries for matching.
    thresholds: HashMap<u64, Vec<Threshold>>,
    /// Durations whose last event was `Idled`. The shared listener never resends it, so a later
    /// registration there catches up from this.
    idled: HashSet<u64>,
    /// Never reused, so a handle cancelled twice cannot reach a later registration.
    next_id: u64,
    /// The last good evaluation's `thresholds` and `idled`, while another runs.
    aside: (HashMap<u64, Vec<Threshold>>, HashSet<u64>),
}

impl IdleRegistry {
    pub fn new(state: Capability) -> Self {
        IdleRegistry {
            inner: Rc::new(RefCell::new(Inner {
                thresholds: HashMap::new(),
                idled: HashSet::new(),
                next_id: 1,
                aside: Default::default(),
            })),
            state,
        }
    }

    /// `idle:register_threshold(sec, on_idle, on_resume)`.
    ///
    /// Registration is local; the command asks the Supervisor to create the listener, with no
    /// acknowledgement. Without `ext_idle_notifier_v1` (ADR-0032), the inert notify half never
    /// fires, which is indistinguishable from a user who never went idle.
    fn register_threshold(&self, sec: u64, on_idle: Function, on_resume: Function) -> u64 {
        let (id, catch_up) = {
            let mut inner = self.inner.borrow_mut();
            let id = inner.next_id;
            inner.next_id += 1;
            let catch_up = inner.idled.contains(&sec).then(|| on_idle.clone());
            inner.thresholds.entry(sec).or_default().push(Threshold { id, on_idle, on_resume });
            (id, catch_up)
        };
        debug!("registered threshold at {sec}s with handle {id}");
        self.state.commands().send("idle", "register", vec![serde_json::json!(sec)]);
        // The seat has been idle past `sec` already: run now, as the event it joined late would have.
        if let Some(on_idle) = catch_up {
            let what = format_args!("mantle.idle:register_threshold({sec}): on_idle");
            call_logged(&on_idle, (), what);
        }
        id
    }

    /// `idle:cancel_threshold(handle)` (ADR-0232). An unknown handle is a no-op, so cancelling
    /// twice is safe. The Supervisor hears about it only when this was the last callback at that
    /// duration, which is the point at which its listener has no user left.
    fn cancel_threshold(&self, id: u64) {
        let mut inner = self.inner.borrow_mut();
        let held = inner.thresholds.iter_mut().find(|(_, entries)| entries.iter().any(|entry| entry.id == id));
        let Some((&sec, entries)) = held else { return };
        entries.retain(|entry| entry.id != id);
        if !entries.is_empty() {
            return;
        }
        inner.thresholds.remove(&sec);
        // The Supervisor destroys this listener, so a later registration's fresh one says `idled`.
        inner.idled.remove(&sec);
        drop(inner);
        self.state.commands().send("idle", "cancel", vec![serde_json::json!(sec)]);
    }

    /// Dispatches `SupervisorFrame::IdleEvent` to every callback for `threshold_sec`. An unregistered
    /// threshold is ignored: its event was in flight when the callbacks were dropped, or the inhibitor
    /// gate replayed it after a reload. Clone callbacks first so one can register another threshold, or
    /// raise, without invalidating the borrow being walked.
    pub fn dispatch_event(&self, threshold_sec: u64, state: shared::IdleState) {
        let callbacks: Vec<Function> = {
            let mut inner = self.inner.borrow_mut();
            let Some(entries) = inner.thresholds.get(&threshold_sec) else { return };
            let callbacks = entries
                .iter()
                .map(|entry| match state {
                    shared::IdleState::Idled => entry.on_idle.clone(),
                    shared::IdleState::Resumed { .. } => entry.on_resume.clone(),
                })
                .collect();
            match state {
                shared::IdleState::Idled => inner.idled.insert(threshold_sec),
                shared::IdleState::Resumed { .. } => inner.idled.remove(&threshold_sec),
            };
            callbacks
        };
        for callback in callbacks {
            match state {
                shared::IdleState::Idled => {
                    let what = format_args!("mantle.idle:register_threshold({threshold_sec}): on_idle");
                    call_logged(&callback, (), what);
                }
                shared::IdleState::Resumed { cause } => {
                    let what = format_args!("mantle.idle:register_threshold({threshold_sec}): on_resume");
                    call_logged(&callback, cause.as_str(), what);
                }
            }
        }
    }

    /// Drops local registrations, and tells the Supervisor to drop the fan-out entries feeding them
    /// (ADR-0158). Silent when nothing was registered, so a config that never asked for a threshold
    /// is not the reason `idle` starts.
    fn forget_thresholds(&self) {
        let mut inner = self.inner.borrow_mut();
        if inner.thresholds.is_empty() {
            return;
        }
        inner.thresholds.clear();
        // A reload's registrations reuse the listener and must not re-run `on_idle` (ADR-0159).
        // ponytail: a later registration in this idle period misses its catch-up; keep the set if needed.
        inner.idled.clear();
        drop(inner);
        self.state.commands().send("idle", "forget_thresholds", Vec::new());
    }

    /// [`Self::forget_thresholds`] before an evaluation, holding what it drops until
    /// [`Self::drop_aside`] or [`Self::restore_aside`] says how the evaluation went.
    pub fn set_aside(&self) {
        let mut inner = self.inner.borrow_mut();
        let thresholds = std::mem::take(&mut inner.thresholds);
        let registered = !thresholds.is_empty();
        inner.aside = (thresholds, std::mem::take(&mut inner.idled));
        drop(inner);
        if registered {
            self.state.commands().send("idle", "forget_thresholds", Vec::new());
        }
    }

    /// The evaluation succeeded: its own registrations replace the ones set aside.
    pub fn drop_aside(&self) {
        self.inner.borrow_mut().aside = Default::default();
    }

    /// The evaluation failed: its registrations go and the ones set aside come back, so a broken
    /// save neither stops auto-lock nor strands a dimmed screen without its `on_resume`.
    pub fn restore_aside(&self) {
        self.forget_thresholds();
        let mut inner = self.inner.borrow_mut();
        (inner.thresholds, inner.idled) = std::mem::take(&mut inner.aside);
        let durations: Vec<u64> = inner.thresholds.keys().copied().collect();
        drop(inner);
        for sec in durations {
            self.state.commands().send("idle", "register", vec![serde_json::json!(sec)]);
        }
    }

    /// The `mantle.idle` member.
    pub fn member(&self) -> IdleMember {
        IdleMember(self.clone())
    }
}

/// `mantle.idle` userdata. Userdata preserves capability-style `mantle.idle:x()` calls without
/// each closure accepting and ignoring Lua's table argument.
pub struct IdleMember(IdleRegistry);

impl IdleMember {
    /// Wrapped capability read signal for `signal::from_userdata`.
    pub fn signal(&self) -> crate::lua::signal::Signal {
        self.0.state.signal()
    }
}

impl UserData for IdleMember {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // Delegate the read half so `mantle.idle` reads like `mantle.privacy` (ADR-0141).
        methods.add_method("get", |lua, this, ()| this.0.state.signal().get_value(lua));
        methods.located_function("map", |lua, (ud, f, before): (mlua::AnyUserData, Function, mlua::Value)| {
            crate::lua::signal::Signal::mapped(lua, ud, f, before)
        });
        methods.located_method("on_change", |_, this, f: Function| {
            this.0.state.add_handler(f);
            Ok(())
        });
        methods.located_method("cancel_threshold", |_, this, id: i64| {
            // A negative handle was never issued, and an unknown handle cancels nothing.
            if let Ok(id) = u64::try_from(id) {
                this.0.cancel_threshold(id);
            }
            Ok(())
        });
        methods.located_method(
            "register_threshold",
            |_, this, (sec, on_idle, on_resume): (i64, Function, Function)| {
                // ext-idle-notify takes a u32 of milliseconds; past it the Supervisor would clamp.
                let Some(sec) = u64::try_from(sec).ok().filter(|sec| (1..=MAX_THRESHOLD_SEC).contains(sec)) else {
                    return Err(mlua::Error::runtime(format!(
                        "mantle.idle:register_threshold: seconds {}",
                        out_of_range(1, MAX_THRESHOLD_SEC, format!("integer {sec}"))
                    )));
                };
                Ok(this.0.register_threshold(sec, on_idle, on_resume))
            },
        );
        methods.located_method("inhibit", |_, this, reason: String| {
            // The Supervisor counts holds per generation, so two callers hold two references to one
            // logind fd and either release leaves the other alive (ADR-0032).
            this.0.state.commands().send("idle", "inhibit", vec![serde_json::json!(reason)]);
            Ok(())
        });
        methods.add_method("release_inhibit", |_, this, ()| {
            this.0.state.commands().send("idle", "release_inhibit", Vec::new());
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use mlua::Lua;
    use shared::{IdleState, RendererFrame, ResumeCause};
    use tokio::sync::mpsc;

    use super::*;
    use crate::lua::capability::tests::queued_command;

    fn lua_with_idle(generation_id: u32) -> (Lua, IdleRegistry, mpsc::UnboundedReceiver<RendererFrame>) {
        let lua = Lua::new();
        let (tx, rx) = mpsc::unbounded_channel();
        let commands = crate::lua::capability::CommandSender::new(generation_id, tx);
        // Tests exercise the method half; drop the `mantle.idle` roster handle (ADR-0141).
        let (state, _handle) = Capability::new("idle", crate::lua::signal::DirtyFlag::new(), commands.clone());
        let registry = IdleRegistry::new(state);
        lua.globals().set("idle", registry.member()).unwrap();
        (lua, registry, rx)
    }

    /// ADR-0232: the handle is local, so the Supervisor hears `cancel` only once nothing local is
    /// left at that duration. Sending it per handle would take the listener out from under the
    /// registration still using it.
    #[test]
    fn cancelling_one_of_two_handles_at_a_duration_stops_its_callback_and_tells_no_one() {
        let (lua, registry, mut rx) = lua_with_idle(4);
        lua.load(
            r#"
            fired = 0
            first = idle:register_threshold(30, function() fired = fired + 1 end, function() end)
            second = idle:register_threshold(30, function() fired = fired + 1 end, function() end)
            idle:cancel_threshold(first)
            idle:cancel_threshold(first)
        "#,
        )
        .exec()
        .unwrap();
        assert_ne!(
            lua.globals().get::<u64>("first").unwrap(),
            lua.globals().get::<u64>("second").unwrap(),
            "each registration needs its own handle"
        );

        registry.dispatch_event(30, shared::IdleState::Idled);
        assert_eq!(lua.globals().get::<u32>("fired").unwrap(), 1, "only the surviving callback runs");
        let actions: Vec<String> =
            std::iter::from_fn(|| queued_command(&mut rx)).map(|envelope| envelope.params.action).collect();
        assert_eq!(
            actions,
            vec!["register", "register"],
            "a cancelled duration still in use tells the Supervisor nothing"
        );

        lua.load("idle:cancel_threshold(second)").exec().unwrap();
        assert_eq!(queued_command(&mut rx).expect("the last handle releases the listener").params.action, "cancel");
    }

    /// ADR-0158: the fan-out entries must go when the callbacks they feed go, and the command must
    /// lead the registrations behind it.
    #[test]
    fn forgetting_thresholds_tells_the_supervisor_before_the_new_tree_registers() {
        let (lua, registry, mut rx) = lua_with_idle(4);
        lua.load("idle:register_threshold(1, function() end, function() end)").exec().unwrap();
        queued_command(&mut rx).expect("the first evaluation registers");

        registry.forget_thresholds();
        lua.load("idle:register_threshold(1, function() end, function() end)").exec().unwrap();

        let forget = queued_command(&mut rx).expect("forgetting must queue a command");
        assert_eq!(forget.params.action, "forget_thresholds");
        assert_eq!(forget.params.generation_id, 4);
        assert!(forget.params.arguments.is_empty(), "it names no threshold and drops every one this generation has");
        assert_eq!(
            queued_command(&mut rx).map(|envelope| envelope.params.action).as_deref(),
            Some("register"),
            "the re-registration must queue behind the forget, or the socket delivers the order that loses it"
        );
    }

    #[test]
    fn register_inhibit_and_release_queue_their_own_commands_register_carrying_only_the_duration() {
        let (lua, _registry, mut rx) = lua_with_idle(4);

        lua.load("idle:register_threshold(300, function() end, function() end)").exec().unwrap();

        let envelope = queued_command(&mut rx).expect("a register command must have been queued");
        assert_eq!(envelope.params.generation_id, 4);
        assert_eq!(envelope.params.capability, "idle");
        assert_eq!(envelope.params.action, "register");
        assert_eq!(envelope.params.arguments, vec![serde_json::json!(300)]);

        lua.load(r#"idle:inhibit("playing a video"); idle:release_inhibit()"#).exec().unwrap();

        let inhibit = queued_command(&mut rx).unwrap();
        assert_eq!(inhibit.params.action, "inhibit");
        assert_eq!(inhibit.params.arguments, vec![serde_json::json!("playing a video")]);
        let release = queued_command(&mut rx).unwrap();
        assert_eq!(release.params.action, "release_inhibit");
        assert!(release.params.arguments.is_empty());
    }

    #[test]
    fn an_idled_event_runs_on_idle_and_a_resumed_event_runs_on_resume() {
        let (lua, registry, _rx) = lua_with_idle(0);
        lua.load(
            r#"
            fired = {}
            idle:register_threshold(30, function() fired[#fired + 1] = "idled" end,
                                        function() fired[#fired + 1] = "resumed" end)
            "#,
        )
        .exec()
        .unwrap();

        registry.dispatch_event(30, IdleState::Idled);
        registry.dispatch_event(30, IdleState::Resumed { cause: ResumeCause::Input });

        let fired: Vec<String> = lua.load("return fired").eval().unwrap();
        assert_eq!(fired, vec!["idled".to_string(), "resumed".to_string()]);
    }

    /// A raising callback must not stop later registrations sharing its duration.
    #[test]
    fn a_raising_callback_does_not_stop_the_rest() {
        let (lua, registry, _rx) = lua_with_idle(0);
        lua.load(
            r#"
            ran = false
            idle:register_threshold(5, function() error("boom") end, function() end)
            idle:register_threshold(5, function() ran = true end, function() end)
            "#,
        )
        .exec()
        .unwrap();

        registry.dispatch_event(5, IdleState::Idled);

        assert!(lua.load("return ran").eval::<bool>().unwrap());
    }
}
