//! Idle capability (`mantle.idle`, ADR-0032). Notify uses the Supervisor's dedicated
//! `ext_idle_notifier_v1` Wayland connection; inhibit uses `org.freedesktop.login1.Manager.Inhibit`
//! on the existing system bus. They share one controller and generation-scoped cleanup.
//!
//! Inhibit also answers inbound on the session bus: `org.freedesktop.ScreenSaver` takes the shared
//! `idle` logind fd (ADR-0231), and `org.freedesktop.PowerManagement` takes a shared `sleep` logind
//! fd that publishes in `sleep_inhibitors` while leaving the idle gate open (ADR-0412).
//!
//! Notify stays inert (silent no-op, logged once) if the protocol is absent or its connection fails.
//! Setup waits for a slow compositor in the background, logged after `IDLE_NOTIFY_SETUP_TIMEOUT`, so
//! [`IdleController::new`] returns before a hung one. Inhibit rides the required system
//! bus, so only its per-request `Inhibit` call can fail (see [`IdleController::inhibit`]).
//!
//! Pure seams hold the decisions: [`notify::register_threshold_entry`] and
//! [`notify::cleanup_generation_thresholds`] for notify, [`inhibit::apply_inhibit`],
//! [`inhibit::apply_release_inhibit`] and [`inhibit::cleanup_generation_inhibit`] for refcounts.
//! [`IdleController`] wraps them with async/Wayland operations.

mod bus;
pub mod controller;
pub mod gate;
pub mod inhibit;
pub mod notify;
pub mod state;

pub use controller::IdleController;
pub use state::IdleState;

/// Actions accepted on an `idle` `CommandEnvelope`; exhaustive dispatch keeps variants and arms in
/// sync. `mantle.idle` has no actions; only its methods and the reload path send these.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdleAction {
    /// Only `seconds` crosses the wire; the callbacks stay Renderer-side.
    Register {
        seconds: u64,
    },
    /// Sent when the Renderer's last callback at `seconds` is cancelled, never per handle
    /// (ADR-0232).
    Cancel {
        seconds: u64,
    },
    // Sent by the Renderer's `IdleRegistry::forget_thresholds` before each evaluation, not by a
    // config (ADR-0158). It rides the same ordered socket as the registrations that follow it,
    // which is the whole point: a reset the Supervisor ran on its own timing landed after them.
    ForgetThresholds,
    Inhibit {
        reason: String,
    },
    ReleaseInhibit,
}

/// `mantle.idle` action dispatch (ADR-0037): matches and spawns every `idle` `CommandEnvelope`;
/// each action carries its registering generation id (ADR-0032/ADR-0006).
pub fn dispatch(controller: &IdleController, envelope: &shared::CommandEnvelope) {
    let generation_id = envelope.params.generation_id;
    let Some(action) = crate::parse_action::<IdleAction>(&envelope.params) else { return };
    match action {
        // Both threshold arms run inline rather than in a spawned task. A forget and the
        // registrations that follow it come off one ordered socket, and two tasks would be free to
        // apply them the other way round, which is the whole failure this pair exists to stop
        // (ADR-0158).
        IdleAction::Register { seconds } => controller.register_threshold(generation_id, seconds),
        IdleAction::Cancel { seconds } => controller.cancel_threshold(generation_id, seconds),
        IdleAction::ForgetThresholds => controller.reset_thresholds(generation_id),
        IdleAction::Inhibit { reason } => {
            let controller = controller.clone();
            crate::task::spawn(async move { controller.inhibit(generation_id, &reason).await });
        }
        IdleAction::ReleaseInhibit => {
            let controller = controller.clone();
            crate::task::spawn(async move { controller.release_inhibit(generation_id).await });
        }
    }
}
