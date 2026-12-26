//! `SupervisorFrame` protocol dispatch and state snapshot hydration.

use shared::{
    CallOutcome, CallResult, Declared, IdleEvent, Inject, ProcessExited, ProcessOutputLine, RendererFrame,
    SetSessionLock, StateSnapshot, SupervisorFrame, error, warn,
};

use super::RendererClient;
use crate::lua;

/// What an inbound frame still owes Wayland after [`RendererClient::handle_frame`]: `ApplyPending`
/// needs `crate::wayland::App`'s surfaces, `SetSessionLock` its SCTK lock state (ADR-0042).
#[derive(Debug, Clone, PartialEq)]
pub enum FrameOutcome {
    /// Fully serviced by [`RendererClient::handle_frame`].
    Handled,
    /// ADR-0042/ADR-0052's `SetSessionLock`, for `crate::wayland::App::set_session_lock`.
    SetSessionLock(SetSessionLock),
    /// A control client's `mantle input`: only `crate::wayland::App` has the surfaces to deliver it
    /// to, and it answers the call.
    Inject { id: u64, inject: Inject },
    /// A successful `Reevaluate`, which may change the surface set (`crate::wayland::App::apply_pending`).
    ApplyPending,
    /// The focused password must follow its new request even without a layout pass.
    SecureRequestChanged,
    /// Icons now resolve to other files under unchanged display lists.
    IconThemeChanged,
}

impl RendererClient {
    /// Hydrates only `snapshot.capability`; no Lua evaluation (`socket` module docs).
    pub(super) fn apply_state_snapshot(&self, snapshot: StateSnapshot) -> mlua::Result<()> {
        let value = crate::lua::json::to_lua(self.loader.lua(), &snapshot.payload)?;
        let Some(handle) = self.capabilities.get(&snapshot.capability) else {
            return Err(mlua::Error::runtime(format!("no capability is named {:?}", snapshot.capability)));
        };
        let previous = handle.hydrate(value);
        // Run `on_change` handlers (ADR-0115) after hydration and before layout. This is the only
        // Lua a push runs, not a `shell.lua` evaluation.
        handle.notify_change(self.loader.lua(), previous);
        Ok(())
    }

    /// Handles one `socket::pump`-decoded frame.
    #[must_use]
    pub fn handle_frame(&mut self, frame: SupervisorFrame) -> FrameOutcome {
        match frame {
            SupervisorFrame::StateSnapshot(snapshot) => {
                let mut request_changed = false;
                let bound = shared::SecureAction::ALL.into_iter().filter(|action| action.binds_request());
                if let Some(capability) =
                    bound.map(shared::SecureAction::capability).find(|bound| bound.as_str() == snapshot.capability)
                {
                    let id = snapshot.payload["request_id"].as_str().filter(|id| !id.is_empty()).map(str::to_owned);
                    request_changed = id.as_ref() != self.request_ids.get(&capability);
                    match id {
                        Some(id) => self.request_ids.insert(capability, id),
                        None => self.request_ids.remove(&capability),
                    };
                }
                if let Err(err) = self.apply_state_snapshot(snapshot) {
                    warn!("failed to convert a pushed StateSnapshot to a Lua value: {err}");
                }
                if request_changed {
                    return FrameOutcome::SecureRequestChanged;
                }
            }
            SupervisorFrame::Reevaluate => {
                if self.reevaluate() {
                    return FrameOutcome::ApplyPending;
                }
            }
            SupervisorFrame::ProcessOutput(ProcessOutputLine { id, stream, line }) => {
                self.process_registry.dispatch_output(id, stream, line);
            }
            SupervisorFrame::ProcessExited(ProcessExited { id, code }) => {
                self.process_registry.dispatch_exit(id, code);
            }
            SupervisorFrame::SetSessionLock(command) => return FrameOutcome::SetSessionLock(command),
            // The Supervisor addresses this process via its own socket (ADR-0032).
            SupervisorFrame::IdleEvent(IdleEvent { generation_id: _, threshold_sec, state }) => {
                self.idle_registry.dispatch_event(threshold_sec, state);
            }
            // ADR-0112: `mantle set`/`mantle toggle`. The refusal goes to the log and back to the
            // waiting client, which exits non-zero with it; the write dirties the scene.
            SupervisorFrame::SetState { id, set } => {
                let outcome = match lua::signal::write_state(self.lua(), &set) {
                    Ok(()) => CallOutcome::Returned(serde_json::Value::Null),
                    Err(why) => {
                        warn!("`mantle` asked to write state {:?} and was refused: {why}", set.name);
                        CallOutcome::Failed(why)
                    }
                };
                if let Err(err) = self.commands.frames().send(RendererFrame::CallResult(CallResult { id, outcome })) {
                    error!("failed to answer the write to state {:?}: {err}", set.name);
                }
            }
            // ADR-0197: `mantle call`. Runs outside layout, like an `on_change` handler, and
            // always answers -- a caller is holding its socket open for this.
            SupervisorFrame::Call(call) => {
                let outcome = lua::action::dispatch(self.lua(), &call.name, &call.arguments);
                // A keybind's caller discards stderr, so the log is where a failure stays visible.
                if let CallOutcome::Failed(why) = &outcome {
                    warn!("`mantle call {}` failed: {why}", call.name);
                }
                let result = CallResult { id: call.id, outcome };
                if let Err(err) = self.commands.frames().send(RendererFrame::CallResult(result)) {
                    error!("failed to answer `mantle call {}`: {err}", call.name);
                }
            }
            // A bare `mantle call`/`set`/`toggle`: what this generation answers for.
            SupervisorFrame::ListDeclared { id, declared } => {
                let outcome = match declared {
                    Declared::Actions => CallOutcome::Returned(lua::action::names(self.lua())),
                    Declared::States => {
                        CallOutcome::Returned(serde_json::json!(lua::signal::declared_states(self.lua())))
                    }
                };
                if let Err(err) = self.commands.frames().send(RendererFrame::CallResult(CallResult { id, outcome })) {
                    error!("failed to answer a `mantle` listing: {err}");
                }
            }
            SupervisorFrame::Inject { id, inject } => return FrameOutcome::Inject { id, inject },
            SupervisorFrame::IconTheme(theme) => {
                if crate::image::icons::follow_portal_theme(theme) {
                    return FrameOutcome::IconThemeChanged;
                }
            }
            // The Supervisor routes these to control clients; one arriving here is a wire fault.
            SupervisorFrame::CallResult(result) => {
                error!("ignoring a CallResult for id {}; nothing here calls", result.id);
            }
        }
        FrameOutcome::Handled
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::client_for;
    use super::*;

    #[test]
    fn a_snapshot_for_an_unknown_capability_is_refused_and_adds_no_member() {
        let (_dir, _, client, _outbound_rx) = client_for("return {}");
        let payload = serde_json::json!(true);
        let snapshot = StateSnapshot { capability: "workspace".to_string(), revision: 1, payload };
        let err = client.apply_state_snapshot(snapshot).unwrap_err();
        assert!(err.to_string().contains("no capability is named \"workspace\""), "{err}");
        assert!(client.loader.lua().load("return mantle.workspace == nil").eval::<bool>().unwrap());
    }

    #[test]
    fn handle_frame_hands_a_set_session_lock_back_to_the_wayland_loop_in_both_directions() {
        // Both directions matter: `locked = true` reaches Wayland for refusal without a `lock`
        // surface (ADR-0052 decision 3); `locked = false` is the only unlock path (ADR-0042).
        let (_dir, _, mut client, _outbound_rx) = client_for(r#"return panel { id = "bar", layer = "top" }"#);

        for command in [SetSessionLock { locked: true, id: 4 }, SetSessionLock { locked: false, id: 4 }] {
            assert_eq!(
                client.handle_frame(SupervisorFrame::SetSessionLock(command)),
                FrameOutcome::SetSessionLock(command)
            );
        }
    }
}
