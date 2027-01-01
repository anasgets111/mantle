//! Every capability's action enum and the types its fields decode into. `supervisor/src/stubs.rs`
//! turns each variant into a typed method, its `///` block the description.

use crate::state::mpris::LoopStatus;
use crate::state::notifications::Urgency;
use crate::state::updates::UpdateCandidate;

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AndroidConnectAction {
    /// Broadcasts identity over UDP to discover nearby devices and prompt them to re-announce.
    Broadcast,
    /// Rings the device to locate it.
    Ring { id: String },
    /// Sends a ping notification with an optional custom message.
    Ping {
        id: String,
        #[serde(default)]
        message: Option<String>,
    },
    /// Sends text to the remote device's clipboard.
    SendClipboard { id: String, text: String },
    /// Sends the current desktop clipboard to the device.
    ShareClipboard { id: String },
    /// Sends existing local files, given as absolute paths, to the device.
    SendFiles {
        id: String,
        #[serde(deserialize_with = "super::absolute_all")]
        files: Vec<String>,
    },
    /// Mounts the device's storage via SFTP and opens it in the file manager.
    Browse { id: String },
    /// Unmounts the device's SFTP storage.
    Unmount { id: String },
    /// Initiates pairing with an unpaired device.
    Pair { id: String },
    /// Unpairs a paired device.
    Unpair { id: String },
    /// Accepts an incoming pairing request from a device.
    AcceptPairing { id: String },
    /// Rejects an incoming pairing request from a device.
    RejectPairing { id: String },
    /// Switches one of the device's plugins on or off; `disabled_plugins` lists the ids. The daemon
    /// drops the connection so the device learns the change, and the device reconnects.
    SetPluginEnabled { id: String, plugin: String, enabled: bool },
    /// Offers paired devices a `name` button that runs `command` on this PC with `sh -c`. Saved to
    /// `runcommand.json`, then the list is resent to every connected paired device.
    AddCommand { name: String, command: String },
    /// Stops offering the command with this `commands[].id`, then resends the list to every
    /// connected paired device. An unknown id does nothing.
    RemoveCommand { id: String },
    /// Switches `clipboard_auto_share` for the device. Takes effect at the next clipboard change.
    SetClipboardAutoShare { id: String, enabled: bool },
}

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ApplicationsAction {
    /// Rescans installed desktop entries. The directories are watched, so only a failed watch
    /// (logged) needs this, or a data directory reached through a symlink that was switched, as Nix
    /// profiles are.
    Refresh,
    /// Launches `entries[].id`, detached; `Terminal=true` entries run in `$TERMINAL`. `opts.env`
    /// sets a variable to a string or unsets it with `false`.
    Launch {
        id: String,
        #[serde(default)]
        opts: LaunchOpts,
    },
    /// Launches an `entries[].actions[].key` on `entries[].id`, detached; inherits the entry's
    /// `Terminal` and `Path`. `opts.env` sets a variable to a string or unsets it with `false`.
    LaunchAction {
        #[serde(deserialize_with = "super::non_empty")]
        id: String,
        #[serde(deserialize_with = "super::non_empty")]
        action: String,
        #[serde(default)]
        opts: LaunchOpts,
    },
    /// Opens an `http`, `https` or `mailto` URL with `xdg-open` (ADR-0103). One over 2048 bytes or
    /// holding whitespace or a control character is refused.
    OpenUrl { url: String },
}

/// Options of a detached launch: `process.detach`'s third argument, `launch`'s second and
/// `launch_action`'s third.
#[derive(Debug, Default, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct LaunchOpts {
    /// Changes to the Supervisor's environment: `NAME = "value"` sets, `NAME = false` unsets.
    #[serde(default, deserialize_with = "super::env_overrides")]
    #[cfg_attr(feature = "schema", schemars(schema_with = "env_schema"))]
    pub env: Vec<(String, Option<String>)>,
}

#[cfg(feature = "schema")]
fn env_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type": "object", "additionalProperties": {"anyOf": [{"type": "string"}, {"const": false}]}})
}

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AudioAction {
    /// Sets a `sinks[].id` or `sources[].id` volume in percent, clamped to `[0, 150]` for a sink and
    /// `[0, 100]` for a source. It need not be the default.
    SetVolume { id: u32, volume: f32 },
    /// Sets a `sinks[].id` or `sources[].id` mute.
    SetMuted { id: u32, muted: bool },
    /// Toggles a `sinks[].id` or `sources[].id` mute.
    ToggleMute { id: u32 },
    /// Sets a `sinks[].id` or `sources[].id` balance, `-1.0` (left) to `1.0` (right), clamped; the
    /// louder side keeps its level.
    SetBalance { id: u32, balance: f32 },
    /// Makes this `sinks[].id` the default output. WirePlumber saves the choice, so a volume change,
    /// re-plug or restart keeps it.
    SetDefaultSink { id: u32 },
    /// Makes this `sources[].id` the default input. WirePlumber saves the choice, so a volume change,
    /// re-plug or restart keeps it.
    SetDefaultSource { id: u32 },
    /// Sets one `channels[]` level of a `sinks[].id` or `sources[].id` in percent, clamped as
    /// `set_volume`. Other channels stay unchanged.
    SetChannelVolume { id: u32, index: u32, volume: f32 },
    /// Sets an `apps[].id` stream's volume in percent, clamped to `[0, 100]`.
    SetAppVolume { id: u32, volume: f32 },
    /// Sets an `apps[].id` stream's mute.
    SetAppMuted { id: u32, muted: bool },
    /// Moves an `apps[].id` stream to a `sinks[].id`, or a recording to a `sources[].id`; `nil`
    /// returns it to the default. WirePlumber keeps the choice for that app.
    SetAppTarget {
        id: u32,
        #[serde(default)]
        device: Option<u32>,
    },
    /// Switches a `cards[].device` to one of its `profiles[].index`. WirePlumber keeps the choice.
    SetCardProfile { device: u32, index: i32 },
    /// Routes a `cards[].device` to one of its `ports[].index`, e.g. headphones instead of speakers.
    /// The port must work under the active profile. WirePlumber keeps the choice.
    SetPort { card: u32, index: i32 },
    /// Replaces the declared virtual devices: each appears in `sinks` or `sources` while listed,
    /// and an empty list removes them. A reload keeps them until the next call; a replaced
    /// Renderer's go.
    /// A change to any kind but a null sink restarts the other kinds' devices, which drop out
    /// briefly.
    SetVirtualDevices {
        #[serde(default, deserialize_with = "super::lua_list")]
        devices: Vec<VirtualDevice>,
    },
    /// Meters these `sinks[].id` and `sources[].id`: `mantle.audio_levels` carries their peaks.
    /// Replaces the last list; an empty one stops every meter, and none runs before the first call.
    /// A reload keeps them until the next call; a replaced Renderer's go.
    SetLevelMeters {
        #[serde(default, deserialize_with = "super::lua_list")]
        ids: Vec<u32>,
    },
}

/// One `set_virtual_devices` entry.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct VirtualDevice {
    pub kind: VirtualKind,
    /// `node.name`, unique among the declared devices.
    #[serde(deserialize_with = "super::non_empty")]
    pub name: String,
    /// `node.description`, the name a mixer shows.
    #[serde(default)]
    pub description: Option<String>,
    /// More arguments for the PipeWire module, or node properties for a null sink, as PipeWire's
    /// docs spell them, e.g. `{ ["filter.graph"] = {...} }`. Each top-level key replaces Mantle's
    /// default for it, `capture.props` included.
    #[serde(default)]
    pub args: serde_json::Map<String, serde_json::Value>,
}

/// What makes a virtual device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum VirtualKind {
    /// A sink that plays nowhere, `support.null-audio-sink`; its monitor records what it receives.
    NullSink,
    /// One sink playing to several, `libpipewire-module-combine-stream`; `args` takes its `stream.rules`.
    Combine,
    /// A sink that plays into the default output, `libpipewire-module-loopback`. For a source
    /// instead, pass `args` with `capture.props = {}` and `playback.props` holding
    /// `["media.class"] = "Audio/Source"` and `["node.name"]`.
    Loopback,
    /// A microphone with the speakers' echo removed, `libpipewire-module-echo-cancel`: the source
    /// is `name`, the sink it listens to `name .. ".sink"`.
    EchoCancel,
    /// A sink through a filter graph such as an equalizer, `libpipewire-module-filter-chain`;
    /// `args` takes its `filter.graph`. For a source, set `capture.props` and `playback.props` as
    /// for a loopback.
    FilterChain,
}

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum BatteryAction {
    /// Turns the system battery's charge threshold on or off through UPower (`EnableChargeThreshold`,
    /// polkit-guarded). Ignored when no system battery reports `charge_threshold`.
    EnableChargeThreshold { enabled: bool },
}

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum BluetoothAction {
    /// Powers the adapter on or off.
    SetEnabled { enabled: bool },
    /// Makes the adapter findable by other devices, or not.
    SetDiscoverable { discoverable: bool },
    /// Clears `discovered_devices` and scans. The request holds, so a scan starts once the adapter
    /// powers on and pauses while a `pair` runs.
    StartDiscovery,
    /// Stops discovery; `discovered_devices` stays.
    StopDiscovery,
    /// Pairs a discovered device, then trusts and connects it.
    Pair { mac: String },
    /// Trusts and connects a paired device.
    Connect { mac: String },
    /// Disconnects a connected device.
    Disconnect { mac: String },
    /// Removes a device from BlueZ, unpairing it.
    Forget { mac: String },
    /// Accepts or rejects a confirmation, authorization or service `pairing_request` for `mac`;
    /// a yes within 750 ms of it appearing is ignored. Entry requests use `secure_submit`.
    AnswerPairing { mac: String, accept: bool },
}

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum BrightnessAction {
    /// Sets the screen backlight, `0` to `100`, fractions allowed; values outside clamp to it.
    Set { percent: f64 },
}

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RadioAction {
    /// Soft-blocks or unblocks every device of `kind`. A hardware block stays.
    SetBlocked { kind: crate::state::radio::RadioKind, blocked: bool },
    /// Soft-blocks or unblocks every radio (airplane mode).
    SetAllBlocked { blocked: bool },
}

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum FoldersAction {
    /// Keeps `watched[path]` listing a folder, absolute or `~/` under `$HOME`. `extensions` match
    /// case-insensitively, dot optional; omitted means every file.
    Watch {
        #[serde(deserialize_with = "super::absolute")]
        path: String,
        #[serde(default, deserialize_with = "super::lua_list")]
        extensions: Vec<String>,
    },
    /// Stops watching `path` (absolute or `~/`) and removes it from `watched`.
    Unwatch {
        #[serde(deserialize_with = "super::absolute")]
        path: String,
    },
}

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ProcessesAction {
    /// Registers `name` (required before `start`) and sets its stop signal, default `TERM`.
    /// Redeclaring updates the signal without touching a running program.
    Declare {
        #[serde(deserialize_with = "super::non_empty")]
        name: String,
        #[serde(default)]
        stop_signal: Option<SignalName>,
    },
    /// Runs `cmd` with `args` (no shell) as its own process group. No-op while `running` or when
    /// `name` is undeclared.
    Start {
        #[serde(deserialize_with = "super::non_empty")]
        name: String,
        #[serde(deserialize_with = "super::non_empty")]
        cmd: String,
        #[serde(default, deserialize_with = "super::lua_list")]
        args: Vec<String>,
    },
    /// Sends `signal` to the program's process (not its group); no-op when not running.
    Signal {
        #[serde(deserialize_with = "super::non_empty")]
        name: String,
        signal: SignalName,
    },
    /// Sends the declared stop signal to the process group, then `KILL` if it is still up 5 s
    /// later; no-op when not running.
    Stop {
        #[serde(deserialize_with = "super::non_empty")]
        name: String,
    },
}

/// A signal name without the `SIG` prefix.
#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "UPPERCASE")]
pub enum SignalName {
    Term,
    Int,
    Hup,
    Quit,
    Usr1,
    Usr2,
    Kill,
    Stop,
    Cont,
}

impl SignalName {
    /// The wire spellings.
    pub const NAMES: &[&str] = &["TERM", "INT", "HUP", "QUIT", "USR1", "USR2", "KILL", "STOP", "CONT"];
}

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum KeyboardAction {
    /// Sets the keyboard backlight, `0` to `100`, fractions allowed; values outside clamp to it.
    SetBacklight { percent: f64 },
    /// Switches to the 0-based configured layout `index`.
    SwitchLayout { index: usize },
}

/// `mantle.lock` actions. There is no `unlock`; only a correct password unlocks (ADR-0042).
#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum LockAction {
    /// Locks the session; a no-op while `active`.
    Lock,
    /// Keeps the lock up `ms` after a correct password for an out-animation (ADR-0190). Clamped to
    /// 600; omitted is `0`.
    SetUnlockAnimation {
        #[serde(default)]
        ms: Option<u64>,
    },
}

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum MprisAction {
    /// Sends a playback command to `players[].id`.
    Control { id: String, cmd: PlayerCommand },
    /// Seeks to an absolute position in microseconds, clamped to `[0, length]` (only `>= 0` when `length` is `nil`).
    Seek { id: String, position_us: i64 },
    /// Seeks by a signed offset in microseconds, unclamped; past the end may skip to the next track.
    SeekRelative { id: String, offset_us: i64 },
    /// Calls Raise; check `players[].can_raise` before calling.
    Raise { id: String },
    /// Calls Quit; check `players[].can_quit` before calling.
    Quit { id: String },
    /// Opens an absolute URI in the player.
    OpenUri { id: String, uri: String },
    /// Sets MPRIS `Volume` in percent; finite values at or above zero are accepted.
    SetVolume { id: String, value: f64 },
    /// Sets MPRIS `LoopStatus`.
    SetLoopStatus { id: String, value: LoopStatus },
    /// Sets MPRIS `Shuffle`.
    SetShuffle { id: String, value: bool },
    /// Sets a positive finite MPRIS playback rate.
    SetRate { id: String, value: f64 },
    /// Inserts a URI after a track id, or after `/org/mpris/MediaPlayer2/TrackList/NoTrack` to prepend.
    TrackListAddTrack { id: String, uri: String, after_track: String, set_as_current: bool },
    /// Removes a track by its TrackList object path.
    TrackListRemoveTrack { id: String, track_id: String },
    /// Starts the track identified by its TrackList object path.
    TrackListGoTo { id: String, track_id: String },
    /// Reads a bounded playlist page into `players[].playlists`.
    PlaylistsGet { id: String, index: u32, count: u32, order: String, reverse: bool },
    /// Activates a playlist by its object path.
    PlaylistsActivate { id: String, playlist_id: String },
}

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PlayerCommand {
    Play,
    Pause,
    PlayPause,
    Next,
    Previous,
    Stop,
}

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum NetworkAction {
    /// Turns NetworkManager networking on or off.
    SetNetworkingEnabled { enabled: bool },
    /// Asks NetworkManager to check the internet again, as after a captive portal login; the result
    /// arrives in `connectivity`.
    CheckConnectivity,
    /// Powers the Wi-Fi radio.
    SetWifiEnabled { enabled: bool },
    /// `false` disconnects every wired device; `true` activates each one's autoconnect profile, and a
    /// device without one stays down.
    SetEthernetEnabled { enabled: bool },
    /// Requests a Wi-Fi scan; a no-op without Wi-Fi hardware.
    Scan,
    /// Requests a scan on the named Wi-Fi interface.
    ScanDevice { id: String },
    /// Joins a network. Without a saved profile, a secured, `hidden` or out-of-range one sets
    /// `password_ssid` and waits for a key.
    Connect { ssid: String, hidden: bool },
    /// Joins through the named Wi-Fi interface; a removed ID is never retargeted.
    ConnectDevice { ssid: String, hidden: bool, id: String },
    /// Drops the one current password request, on any Wi-Fi device; a join already running continues.
    CancelConnect,
    /// Stops the one current join on any Wi-Fi device, deleting a profile the join created.
    AbortConnect,
    /// Deletes every saved profile for this SSID.
    Forget { ssid: String },
    /// Disconnects Wi-Fi; NetworkManager does not autoconnect it again until the next join.
    DisconnectWifi,
    /// Disconnects the named Wi-Fi interface.
    DisconnectWifiDevice { id: String },
    /// Activates the saved VPN or WireGuard profile with this UUID. A missing secret raises `vpn_secret`.
    ConnectVpn { uuid: String },
    /// Deactivates the VPN or WireGuard profile with this UUID.
    DisconnectVpn { uuid: String },
    /// Declines the pending `vpn_secret` request, failing that activation.
    CancelVpnSecret,
    /// Edits the saved profile with this UUID and writes it to disk; keys `edit` leaves out keep their value.
    /// Needs NetworkManager 1.44+. An active profile's device keeps the old settings until
    /// `reapply_profile` or its next activation.
    UpdateProfile {
        #[serde(deserialize_with = "super::non_empty")]
        uuid: String,
        edit: ProfileEdit,
    },
    /// Deletes the saved profile with this UUID.
    DeleteProfile {
        #[serde(deserialize_with = "super::non_empty")]
        uuid: String,
    },
    /// Applies the saved settings of the profile with this UUID, without reconnecting, on
    /// `interface` or on every device it is active on. When NetworkManager refuses a change,
    /// `error` says so and `activate_profile` applies it by reconnecting.
    ReapplyProfile {
        #[serde(deserialize_with = "super::non_empty")]
        uuid: String,
        #[serde(default, deserialize_with = "super::some_non_empty")]
        interface: Option<String>,
    },
    /// Activates the profile with this UUID on `interface`, or on a device NetworkManager picks. A
    /// VPN or WireGuard profile goes through `connect_vpn`. A Wi-Fi profile without a saved key
    /// fails; join with `connect` instead.
    ActivateProfile {
        #[serde(deserialize_with = "super::non_empty")]
        uuid: String,
        #[serde(default, deserialize_with = "super::some_non_empty")]
        interface: Option<String>,
    },
    /// Deactivates the profile with this UUID wherever it is active.
    DeactivateProfile {
        #[serde(deserialize_with = "super::non_empty")]
        uuid: String,
    },
}

/// `network:update_profile`'s table. Absent keys keep their value; one invalid key raises at the call.
#[derive(Debug, Default, PartialEq, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ProfileEdit {
    pub autoconnect: Option<bool>,
    /// `-999` to `999`; higher wins among profiles that can autoconnect on one device.
    #[serde(default, deserialize_with = "super::priority")]
    pub autoconnect_priority: Option<i32>,
    pub metered: Option<crate::state::network_profiles::Metered>,
    /// IPv4 addresses only.
    #[serde(default, deserialize_with = "super::ipv4")]
    pub ipv4: Option<IpEdit>,
    /// IPv6 addresses only.
    #[serde(default, deserialize_with = "super::ipv6")]
    pub ipv6: Option<IpEdit>,
}

/// `ProfileEdit.ipv4` and `.ipv6`. A list replaces the saved one and `{}` clears it.
#[derive(Debug, Default, PartialEq, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct IpEdit {
    /// `"manual"` needs `addresses`.
    pub method: Option<IpMethod>,
    /// `"address/prefix"` strings.
    #[serde(default, deserialize_with = "super::replacing_list")]
    pub addresses: Option<Vec<String>>,
    /// An address, or `""` to remove it; needs `addresses`.
    pub gateway: Option<String>,
    /// DNS server addresses, in order. Replaces DNS-over-TLS entries too.
    #[serde(default, deserialize_with = "super::replacing_list")]
    pub dns: Option<Vec<String>>,
    /// Search domains.
    #[serde(default, deserialize_with = "super::replacing_list")]
    pub dns_search: Option<Vec<String>>,
    /// Use only `dns`, ignoring servers from DHCP or router advertisements.
    pub ignore_auto_dns: Option<bool>,
}

/// NetworkManager's IP method, spelled as `IpSettings.method` reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
pub enum IpMethod {
    Auto,
    /// IPv6 only: DHCPv6 without router advertisements.
    Dhcp,
    Manual,
    LinkLocal,
    /// Shares this connection with other devices.
    Shared,
    /// IPv6 only: leaves IPv6 to the kernel.
    Ignore,
    Disabled,
}

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum NotificationsAction {
    /// Removes a queued notification.
    Dismiss { id: u32 },
    /// Invokes an `actions[].key`, or `"default"`; removes the notification unless it is resident.
    InvokeAction {
        id: u32,
        #[serde(deserialize_with = "super::non_empty")]
        key: String,
    },
    /// Sends reply text to a notification with `has_reply`; removes it unless it is resident.
    Reply { id: u32, text: String },
    /// Sets an urgency tier's sound: an existing file under `/usr/share`, `/usr/local/share`, `/opt`
    /// or `$XDG_DATA_HOME`, else ignored; `path` may start with `~/`, and `""` clears the tier.
    /// Only Ogg Vorbis and 16-bit PCM WAV play.
    SetSound {
        urgency: Urgency,
        #[serde(deserialize_with = "super::absolute_or_empty")]
        path: String,
    },
    /// Gates non-critical notification sounds.
    SetDnd { enabled: bool },
    /// Mutes non-critical sounds like `set_dnd`, without changing `dnd`.
    SetQuiet { enabled: bool },
    /// Silences every sound from an app, critical included, matched exactly on `app_name` or
    /// `desktop_entry`.
    SetAppMuted { app: String, muted: bool },
    /// Pauses every expiry countdown for `seconds`, capped at 300; `0` releases the hold.
    HoldExpiry { seconds: u64 },
}

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PowerAction {
    /// Switches to one of `profiles`; a name not in it, or one the daemon rejects, is logged and
    /// `active_profile` stays.
    SetProfile { name: String },
}

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SysinfoAction {
    /// Sets poll intervals; every one starts at `0`, so nothing is read until this. The first
    /// reading is immediate, later ones land on the wall-clock second; CPU, network and disk rates need two.
    Configure { intervals: SysinfoConfigure },
}

/// `sysinfo:configure`'s table. Absent keys keep their interval; an unknown or wrong-typed key raises at the call.
#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct SysinfoConfigure {
    /// Seconds between CPU reads; `0` (the default) stops them.
    pub cpu_interval: Option<u64>,
    /// Seconds between memory and swap reads; `0` (the default) stops them.
    pub ram_interval: Option<u64>,
    /// Seconds between temperature reads; `0` (the default) stops them.
    pub temp_interval: Option<u64>,
    /// Seconds between disk space reads; `0` (the default) stops them.
    pub disk_interval: Option<u64>,
    /// Seconds between GPU telemetry reads; `0` (the default) stops them.
    pub gpu_interval: Option<u64>,
    /// Seconds between network throughput reads; `0` (the default) stops them.
    pub net_interval: Option<u64>,
    /// Seconds between per-disk I/O rate reads; `0` (the default) stops them. Rates fill only disks
    /// that `disk_interval` has listed.
    pub io_interval: Option<u64>,
}

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum StorageAction {
    /// Loads a JSON file, absolute or `~/` under `$HOME`, into `contents[expanded path]`, filling missing top-level keys from
    /// `defaults`. `persistent_table` sends this; stored values win over defaults.
    Open {
        #[serde(deserialize_with = "super::absolute")]
        path: String,
        #[serde(default)]
        defaults: Option<serde_json::Map<String, serde_json::Value>>,
    },
    /// Sets `key` in a declared file (`path` absolute or `~/`), `nil` deleting it; saved within 2 s.
    Set {
        #[serde(deserialize_with = "super::absolute")]
        path: String,
        key: String,
        #[serde(default)]
        value: serde_json::Value,
    },
}

#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PolkitAction {
    /// Dismisses the prompt; the requesting program sees the request cancelled.
    Cancel,
    /// Authenticates as `uid`, one of `identities`. Clears the prompt and error; the next submit
    /// starts PAM for it. After a submit it ends that conversation, which PAM may count as a failure.
    SelectIdentity { uid: u32 },
}

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum GreeterAction {
    /// Names the account to log in, ending any other login. PAM starts at the first submit, because
    /// ending a login that waits at a prompt counts as a failed password.
    Login { user: String },
    /// Starts PAM for `user` before anything is typed, for a fingerprint. Ignored while PAM runs.
    Begin,
    /// Ends the login and clears everything but `sessions`.
    Cancel,
    /// Starts the session `id` from `sessions` once `authenticated`, then exits Mantle.
    StartSession { id: String },
}

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum TrayAction {
    /// Left-click activation at screen coordinates `x`, `y`; a no-op when `item_is_menu`.
    Activate { id: String, x: i32, y: i32 },
    /// Context-menu activation at screen coordinates `x`, `y`.
    ContextMenu { id: String, x: i32, y: i32 },
    /// Middle-click activation at screen coordinates `x`, `y` (ADR-0074).
    SecondaryActivate { id: String, x: i32, y: i32 },
    /// Scrolls the icon by `delta` along `orientation` (ADR-0074).
    Scroll { id: String, delta: i32, orientation: ScrollOrientation },
    /// Clicks the item's `MenuItem.id`.
    ActivateMenuItem { id: String, menu_item_id: i32 },
    /// Tells the application submenu `submenu_id` is opening, then refetches the menu unless it
    /// answers that nothing changed.
    MenuWillShow { id: String, submenu_id: i32 },
}

/// The `tray:scroll` axis, sent to the item as spelled.
#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ScrollOrientation {
    Vertical,
    Horizontal,
}

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum UpdatesAction {
    /// Checks for upgrades now, even when dormant; ignored while `checking`.
    Check,
    /// Sets the check schedule and AUR use, and seeds a remembered check.
    Configure { config: UpdatesConfigure },
    /// Runs a full upgrade through `pkexec`: `pacman -Syu --noconfirm`, or `aur_helper` when `aur`
    /// is on; `dnf upgrade -y --refresh`; `apt-get update` then `apt-get upgrade --with-new-pkgs`.
    /// Ignored while `installing`. Does not recheck afterwards.
    Install,
}

/// `configure`'s table. An unknown or wrong-typed key raises at the call.
#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct UpdatesConfigure {
    /// Seconds between scheduled checks, the first at once unless `last_successful_check` is
    /// younger; `0` checks only on `check`. Time asleep counts. A failed check retries after 5
    /// minutes, then 10, 20 and so on, never longer than `interval`.
    #[serde(rename = "interval")]
    pub interval_secs: u64,
    /// Persisted Unix seconds of the last successful check. Seeds `last_successful_check` only
    /// while that is `nil`, so a restart need not recheck at once.
    pub checked_at: Option<i64>,
    /// Persisted `packages` from that check, seeded on the same terms; ignored without `checked_at`.
    #[serde(default, deserialize_with = "super::lua_list")]
    pub packages: Vec<UpdateCandidate>,
    /// Also check the AUR and install through `aur_helper` (ADR-0250). Sends every foreign package
    /// name to aur.archlinux.org and builds without PKGBUILD review.
    #[serde(default)]
    pub aur: bool,
}

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WorkspacesAction {
    /// Focuses a `WorkspaceEntry.id`. Hyprland creates a missing number and sway a missing name;
    /// niri ignores it. mango shows only that tag on its output and focuses the output.
    Focus { id: String },
    /// Shows or hides a `special[].name` on Hyprland, creating an unknown one; no-op elsewhere.
    ToggleSpecial {
        #[serde(deserialize_with = "super::non_empty")]
        name: String,
    },
    /// Moves a `WorkspaceEntry.id` to a 1-based position on its own output, counted as `number` is.
    /// `0` counts as `1`, and an index past the end as the last. An unknown id is ignored. niri only.
    MoveToIndex {
        #[serde(deserialize_with = "super::non_empty")]
        id: String,
        index: usize,
    },
    /// Opens or closes the overview; no change when it already is. On mango it acts on the focused
    /// output. No-op on Hyprland and sway.
    SetOverview { open: bool },
}

// An action a backend does not support logs at debug and does nothing.
#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WindowsAction {
    /// Focuses a window.
    Focus {
        #[serde(deserialize_with = "super::non_empty")]
        id: String,
    },
    /// Asks the compositor to close the window.
    Close {
        #[serde(deserialize_with = "super::non_empty")]
        id: String,
    },
    /// Sets fullscreen on or off. On niri from 26.12.
    SetFullscreen {
        #[serde(deserialize_with = "super::non_empty")]
        id: String,
        fullscreen: bool,
    },
    /// Sets minimized on or off; wlr only.
    SetMinimized {
        #[serde(deserialize_with = "super::non_empty")]
        id: String,
        minimized: bool,
    },
    /// Sets maximized on or off; no-op on sway and mango. On niri from 26.12.
    SetMaximized {
        #[serde(deserialize_with = "super::non_empty")]
        id: String,
        maximized: bool,
    },
    /// Moves a window to a workspace; no-op on mango and wlr.
    MoveToWorkspace {
        #[serde(deserialize_with = "super::non_empty")]
        id: String,
        workspace_id: String,
    },
    /// Moves the window's whole column to a 1-based position on its workspace and focuses the window.
    /// `0` counts as `1`, and an index past the end as the last. Ignores a floating window. niri only.
    MoveToIndex {
        #[serde(deserialize_with = "super::non_empty")]
        id: String,
        index: usize,
    },
    /// Floats or tiles a window; no change when it already is. No-op on wlr.
    SetFloating {
        #[serde(deserialize_with = "super::non_empty")]
        id: String,
        floating: bool,
    },
}

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OutputsAction {
    /// Changes a connected screen at once and starts a 15 s countdown, after which it changes back unless
    /// `keep` was called. More `set` calls join the countdown and restart it. A setting the screen does
    /// not offer, or turning off the last lit screen, sets `error` and changes nothing.
    Set {
        #[serde(deserialize_with = "super::non_empty")]
        name: String,
        settings: crate::state::outputs::OutputSettings,
    },
    /// Ends the countdown and saves the changes, to apply again at every start, compositor config
    /// reload and plug-in.
    Keep,
    /// Undoes the changes now.
    Revert,
    /// Lights or blanks one screen, at once, with no countdown and never saved. No-op on niri.
    Power {
        #[serde(deserialize_with = "super::non_empty")]
        name: String,
        on: bool,
    },
    /// Lights or blanks every enabled screen, at once, with no countdown and never saved. On niri any input
    /// lights them again.
    PowerAll { on: bool },
}

#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ClockAction {
    /// Sets the push interval, `1` second until this. Each push lands on a wall-clock multiple of
    /// it, and one lands at once.
    Configure { settings: ClockConfigure },
}

/// `clock:configure`'s table. An absent `interval` keeps the current one; an unknown key raises at the call.
#[derive(Debug, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ClockConfigure {
    /// Seconds between pushes, each on a multiple of it since the epoch, so `60` lands on every
    /// minute; `1` is the default and `0` stops them.
    pub interval: Option<u64>,
}
