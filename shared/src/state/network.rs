//! `mantle.network` snapshot payload.

use serde::Serialize;

/// One scanned network in `available_networks`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct AccessPointInfo {
    /// Network name, `""` for hidden networks; one entry per SSID, from its strongest access point.
    pub ssid: String,
    /// Signal strength, `0` to `100`.
    pub strength: u8,
    /// Needs a key: WEP, WPA or RSN.
    pub secure: bool,
    /// `"2.4 GHz"`, `"5 GHz"`, `"6 GHz"`, or empty for a frequency outside those bands.
    pub band: String,
    /// The Wi-Fi device is associated with this SSID.
    pub active: bool,
    /// A saved NetworkManager profile compatible with this device names this SSID.
    pub saved: bool,
}

/// A failed join, as `connect_error`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct JoinError {
    /// The network the join was for.
    pub ssid: String,
    /// Display text, such as `"wrong password"` or `"network not found"`.
    pub message: String,
}

/// `vpns[].kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum VpnKind {
    /// A plugin VPN.
    Vpn,
    /// A native WireGuard profile.
    Wireguard,
}

/// One saved NetworkManager VPN profile in `vpns`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct VpnInfo {
    /// Profile name.
    pub id: String,
    pub kind: VpnKind,
    /// Profile UUID; pass it to `connect_vpn` and `disconnect_vpn`.
    pub uuid: String,
    /// The profile is activated.
    pub active: bool,
    /// The profile is being activated, including while it waits for a secret.
    pub activating: bool,
}

/// A failed VPN activation, as `vpn_error`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct VpnError {
    /// The profile the activation was for.
    pub uuid: String,
    /// Display text, such as `"login failed"` or `"connection timed out"`.
    pub message: String,
}

/// NetworkManager asking for VPN secrets, as `vpn_secret`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct VpnSecretRequest {
    /// Request ID. A secure field for `fields[i]` uses `name = request.id .. "/" .. fields[i]`.
    pub id: String,
    /// UUID of the profile being activated.
    pub uuid: String,
    /// Name of that profile.
    pub vpn_id: String,
    /// Secret keys still to enter, such as `"password"`; each entered key leaves the list.
    pub fields: Vec<String>,
    /// NetworkManager rejected the previous secrets and asks again.
    pub retry: bool,
}

/// `wifi_devices[].state`: NetworkManager's `Device.State`. Connecting states are `"prepare"`,
/// `"config"`, `"need_auth"`, `"ip_config"`, `"ip_check"` and `"secondaries"`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WifiDeviceState {
    /// Unknown, unmanaged, unreadable, or an unrecognized state number.
    #[default]
    Unknown,
    /// Cannot activate now, such as radio off.
    Unavailable,
    /// Ready and not connected.
    Disconnected,
    /// Connecting: preparing the interface.
    Prepare,
    /// Connecting: associating with the access point.
    Config,
    /// Connecting: waiting for a key or secret.
    NeedAuth,
    /// Connecting: requesting IP configuration.
    IpConfig,
    /// Connecting: verifying IP connectivity.
    IpCheck,
    /// Connecting: waiting for secondary connections such as a VPN.
    Secondaries,
    /// Connected.
    Activated,
    /// Disconnecting.
    Deactivating,
    /// Activation failed.
    Failed,
}

/// `connectivity`: what NetworkManager's last internet check found.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Connectivity {
    /// Not checked yet, unreadable, or an unrecognized number.
    #[default]
    Unknown,
    /// No network.
    None,
    /// A captive portal answers instead of the internet: a login page is waiting.
    Portal,
    /// On a network that does not reach the internet, with no portal found.
    Limited,
    /// The internet answers.
    Full,
}

/// One Wi-Fi interface, with its own scan, join, address and access points. `connected` means
/// activated here, while the flat `connected` means a default route; `ssid` never uses `"Ethernet"`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WifiDeviceInfo {
    /// Interface name, such as `"wlan0"`; pass it to actions ending in `_device`.
    pub id: String,
    /// NetworkManager `Device.State`; `"prepare"`, `"config"`, `"need_auth"`, `"ip_config"`,
    /// `"ip_check"` and `"secondaries"` mean connecting.
    pub state: WifiDeviceState,
    /// A scan is in flight on this interface.
    pub scanning: bool,
    /// This interface has an activated connection.
    pub connected: bool,
    /// Associated SSID, or `nil`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssid: Option<String>,
    /// Associated access point strength, `0` to `100`.
    pub strength: u8,
    /// IPv4 address without prefix, or `nil`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wifi_ip: Option<String>,
    /// DNS servers this interface uses, IPv4 then IPv6, as NetworkManager lists them; empty when
    /// it has none or is not activated.
    pub dns: Vec<String>,
    /// SSID of this interface's current join, or `nil`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connecting_ssid: Option<String>,
    /// Failed join on this interface, or `nil`; cleared by the next join or `cancel_connect`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_error: Option<JoinError>,
    /// SSID awaiting a password on this interface, or `nil`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password_ssid: Option<String>,
    /// Visible networks on this interface: one per SSID, at most 20, ordered associated,
    /// then saved, then strongest.
    pub available_networks: Vec<AccessPointInfo>,
}

/// `mantle.network`'s payload (ADR-0037).
// Re-derived from NetworkManager on each `NetworkSignal` (ADR-0029).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct NetworkState {
    /// Every Wi-Fi interface, primary first. IDs are interface names, never NetworkManager object paths.
    pub wifi_devices: Vec<WifiDeviceInfo>,
    /// A connection carries the default route; `false` means offline.
    pub connected: bool,
    /// Whether the internet answers, by NetworkManager's own check; `"portal"` means a login page is
    /// in the way. Only a guess while `connectivity_check` is `false`.
    pub connectivity: Connectivity,
    /// NetworkManager's internet check is configured and on. When `false`, no portal is found and
    /// `"full"` only means a default route.
    pub connectivity_check: bool,
    /// `"Ethernet"` when the default route is wired, else the associated SSID, else `nil`. An
    /// association still getting an address has an `ssid` while `connected` is `false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssid: Option<String>,
    /// Wi-Fi radio power (`WirelessEnabled`); can be `true` with no Wi-Fi hardware, see `wifi_present`.
    pub wifi_enabled: bool,
    /// At least one Wi-Fi device exists.
    pub wifi_present: bool,
    /// At least one wired device exists, cable or not.
    pub ethernet_present: bool,
    /// NetworkManager networking is on (`NetworkingEnabled`).
    pub networking_enabled: bool,
    /// A wired device is activated; `set_ethernet_enabled`'s read-back, unlike carrier.
    pub ethernet_enabled: bool,
    /// The first activated wired device's IPv4 address without prefix, or `nil`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ethernet_ip: Option<String>,
    /// The first activated wired device's DNS servers, IPv4 then IPv6; empty when it has none or none is activated.
    pub ethernet_dns: Vec<String>,
    /// The first activated wired device's link speed in Mb/s; `nil` when unknown or none is activated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ethernet_speed: Option<u32>,
    /// The current join's SSID on any Wi-Fi device, or `nil`; clears on a verdict or `abort_connect`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connecting_ssid: Option<String>,
    /// The last failed join on any Wi-Fi device, or `nil` before any or after a success. Kept until the next
    /// `connect`, `cancel_connect` or `abort_connect`; check its `ssid` before showing it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_error: Option<JoinError>,
    /// The join SSID awaiting a password from a `network`/`connect` secure field on any device, or
    /// `nil`. Also set after a rejected key; cleared when a join starts or by `cancel_connect`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password_ssid: Option<String>,
    /// Saved VPN and WireGuard profiles, ordered by name.
    pub vpns: Vec<VpnInfo>,
    /// The last failed VPN activation, or `nil` before any or after the next `connect_vpn`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vpn_error: Option<VpnError>,
    /// The one pending VPN secret request, or `nil`. Answer it with `network`/`vpn_secret` secure
    /// fields or drop it with `cancel_vpn_secret`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vpn_secret: Option<Box<VpnSecretRequest>>,
}
