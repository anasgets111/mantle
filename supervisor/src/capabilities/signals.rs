use shared::Capability;
use shared::state::audio::AudioState;
use shared::state::audio_levels::AudioLevelsState;
use shared::state::bluetooth::BluetoothState;
use shared::state::idle::IdleState;
use shared::state::keyboard::KeyboardState;
use shared::state::network::NetworkState;
use shared::state::network_profiles::NetworkProfilesState;
use shared::state::secrets::SecretsState;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// A received signal waiting for [`Capabilities::push`](super::Capabilities::push).
/// [`Signals::next`] only awaits `recv()`, so losing the `tokio::select!` race drops no signal.
#[derive(Debug)]
pub enum Signal {
    AndroidConnect,
    /// Carries mixer state directly, not a controller name.
    Audio(AudioState),
    /// The mixer's peak meters, beside `Audio` so 30 pushes a second carry only levels.
    AudioLevels(AudioLevelsState),
    /// Worker capabilities send finished state, like `Audio`.
    Network(NetworkState),
    /// The network worker's profile list, beside `Network` so a strength tick does not resend it.
    NetworkProfiles(NetworkProfilesState),
    Bluetooth(BluetoothState),
    Tray,
    Mpris,
    Notifications,
    Sysinfo,
    Keyboard(KeyboardState),
    Battery,
    Brightness,
    Radio,
    Workspaces,
    Windows,
    Outputs,
    Power,
    Applications,
    Folders,
    Storage,
    Processes,
    Clock,
    Privacy,
    Appearance,
    Updates,
    /// Carries inhibitor state directly; no controller reads it back (ADR-0141).
    Idle(IdleState),
    Secrets(SecretsState),
}

/// The newest value queued on `rx`. Cancel-safe: `recv` is the only await.
async fn recv_latest<T>(rx: &mut UnboundedReceiver<T>) -> Option<T> {
    let mut latest = rx.recv().await?;
    while let Ok(newer) = rx.try_recv() {
        latest = newer;
    }
    Some(latest)
}

/// Declares each capability channel once, generating [`Signals`], [`Senders`], cancel-safe
/// [`Signals::next`], and their constructor.
///
/// One macro replaces four hand-kept lists. Adding `shared::Capability` then fails `start` and
/// `dispatch`; filling them without a signal path would otherwise build while Lua reads `nil`, the
/// silent failure ADR-0076 removes.
///
/// Every roster variant appears in `channels` or `without_channel`; the exhaustive helper makes a
/// missing row an `E0004` here. `Signal` stays hand-written because variants choose their payload;
/// per-variant doc comments would flatten to punctuation in a macro row, while
/// [`Capabilities::push`](super::Capabilities::push) guards the mapping exhaustively. Each compiler error names the next required edit.
macro_rules! capability_channels {
    (
        channels {
            $($variant:ident => $field:ident : $payload:ty, $pattern:pat => $signal:expr;)+
        }
        without_channel { $($no_channel:ident),* $(,)? }
    ) => {
        /// Receiving half of each capability channel.
        pub struct Signals {
            $($field: UnboundedReceiver<$payload>,)+
        }

        /// Sending half handed to controllers.
        pub(super) struct Senders {
            $(pub(super) $field: UnboundedSender<$payload>,)+
        }

        impl Senders {
            /// Builds both halves for each channel-bearing roster entry.
            pub(super) fn channels() -> (Self, Signals) {
                // Bind both halves once, then partially move each into its struct.
                $(let $field = unbounded_channel();)+
                (Self { $($field: $field.0,)+ }, Signals { $($field: $field.1,)+ })
            }
        }

        impl Signals {
            /// Awaits the first signal, folding whatever else its channel has queued into it: each
            /// push reads current state, so a burst of install output lines is one push, not
            /// hundreds. [`recv_latest`] is cancel-safe; `None` requires all senders to drop, which
            /// cannot happen while [`Capabilities`](super::Capabilities) lives.
            pub async fn next(&mut self) -> Option<Signal> {
                tokio::select! {
                    $($pattern = recv_latest(&mut self.$field) => Some($signal),)+
                    else => None,
                }
            }
        }

        /// Exhaustiveness guard for roster entries without a channel.
        #[allow(dead_code)]
        fn every_capability_has_a_channel_row(capability: Capability) {
            match capability {
                $(Capability::$variant => {})+
                $(Capability::$no_channel => {})*
            }
        }
    };
}

capability_channels! {
    channels {
        AndroidConnect => android_connect: (), Some(()) => Signal::AndroidConnect;
        // Mixer sends state directly (see `Signal::Audio`).
        Audio => audio: AudioState, Some(state) => Signal::Audio(state);
        AudioLevels => audio_levels: AudioLevelsState, Some(state) => Signal::AudioLevels(state);
        // Workers send finished state (see `spawn_worker`).
        Network => network: NetworkState, Some(state) => Signal::Network(state);
        NetworkProfiles => network_profiles: NetworkProfilesState, Some(state) => Signal::NetworkProfiles(state);
        Bluetooth => bluetooth: BluetoothState, Some(state) => Signal::Bluetooth(state);
        // Unit channels only wake a push: each push reads current state.
        Tray => tray: (), Some(()) => Signal::Tray;
        Mpris => mpris: (), Some(()) => Signal::Mpris;
        Notifications => notifications: (), Some(()) => Signal::Notifications;
        Sysinfo => sysinfo: (), Some(()) => Signal::Sysinfo;
        Keyboard => keyboard: KeyboardState, Some(state) => Signal::Keyboard(state);
        Privacy => privacy: (), Some(()) => Signal::Privacy;
        Appearance => appearance: (), Some(()) => Signal::Appearance;
        Updates => updates: (), Some(()) => Signal::Updates;
        Battery => battery: (), Some(()) => Signal::Battery;
        Clock => clock: (), Some(()) => Signal::Clock;
        Brightness => brightness: (), Some(()) => Signal::Brightness;
        Radio => radio: (), Some(()) => Signal::Radio;
        Workspaces => workspaces: (), Some(()) => Signal::Workspaces;
        Windows => windows: (), Some(()) => Signal::Windows;
        Outputs => outputs: (), Some(()) => Signal::Outputs;
        Power => power: (), Some(()) => Signal::Power;
        Applications => applications: (), Some(()) => Signal::Applications;
        Folders => folders: (), Some(()) => Signal::Folders;
        Storage => storage: (), Some(()) => Signal::Storage;
        Processes => processes: (), Some(()) => Signal::Processes;
        // `idle/controller.rs`'s inhibitor watch owns and sends state, like `Audio` (ADR-0141).
        Idle => idle: IdleState, Some(state) => Signal::Idle(state);
        Secrets => secrets: SecretsState, Some(state) => Signal::Secrets(state);
    }
    // `lock` has no channel: boot-built in `main.rs` for relock (ADR-0060), it reports through
    // existing `LockOutcome` frames, not a `StateSnapshot` (ADR-0052 decision 4).
    without_channel { Lock, Polkit }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_burst_on_one_channel_is_one_signal_carrying_the_newest_state() {
        let (senders, mut signals) = Senders::channels();
        for n in 1..=3 {
            senders.updates.send(()).unwrap();
            senders.keyboard.send(KeyboardState { backlight_percent: Some(n), ..KeyboardState::default() }).unwrap();
        }
        let mut seen = vec![signals.next().await.unwrap(), signals.next().await.unwrap()];
        seen.sort_by_key(|signal| matches!(signal, Signal::Updates));
        assert!(matches!(&seen[0], Signal::Keyboard(state) if state.backlight_percent == Some(3)), "{seen:?}");
        assert!(matches!(seen[1], Signal::Updates));
        let pending = tokio::time::timeout(std::time::Duration::from_millis(10), signals.next()).await;
        assert!(pending.is_err(), "the burst must leave nothing queued");
    }
}
