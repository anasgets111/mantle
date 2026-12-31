//! The pure half of `network:connect`: an intent and its secret shaped into NetworkManager's dict,
//! and a failed join's reason into display text. No D-Bus, so all of it tests without a peer.

use std::collections::HashMap;

use shared::Zeroize;
use zbus::zvariant::Value;

use super::proxies::{REASON_NO_SECRETS, REASON_SSID_NOT_FOUND, REASON_SUPPLICANT_TIMEOUT, REASON_USER_REQUESTED};
use super::scan::Security;

/// Failures before `NetworkController::connect` reaches NetworkManager. `Display` supplies both
/// the log line and `NetworkState::connect_error`, so each says the attempt never started.
#[derive(Debug)]
pub(super) enum ConnectError {
    UnknownWifiDevice(String),
    Ssid(&'static str),
    InvalidSecret(String),
    /// The network cannot take what was typed, so NetworkManager was not asked.
    ImpossibleKey(&'static str),
    /// Enterprise: NetworkManager needs a username at least, and cannot fill one in.
    NeedsMoreThanAKey,
    Dbus(zbus::Error),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownWifiDevice(id) if id.is_empty() => write!(f, "no Wi-Fi device is present"),
            Self::UnknownWifiDevice(id) => write!(f, "Wi-Fi device {id:?} is unavailable"),
            Self::Ssid(message) => f.write_str(message),
            Self::InvalidSecret(message) => write!(f, "secret is not valid UTF-8: {message}"),
            Self::ImpossibleKey(message) => f.write_str(message),
            Self::NeedsMoreThanAKey => f.write_str("this network needs more than a password, which is not supported"),
            Self::Dbus(err) => write!(f, "{err}"),
        }
    }
}

impl From<zbus::Error> for ConnectError {
    fn from(err: zbus::Error) -> Self {
        Self::Dbus(err)
    }
}

/// Maps the Wi-Fi device's `StateChanged` reason for a failed join to display text. The active
/// connection's reason is no use here: it is `DEVICE_DISCONNECTED` for every device failure.
///
/// Other reasons are wired, modem, or dependency failures. A Wi-Fi row cannot act on them, so they
/// collapse to "connection failed".
pub(super) fn connect_error_text(reason: u32) -> &'static str {
    match reason {
        REASON_NO_SECRETS => "wrong password",
        REASON_SUPPLICANT_TIMEOUT => "connection timed out",
        REASON_SSID_NOT_FOUND => "network not found",
        REASON_USER_REQUESTED => "disconnected",
        _ => "connection failed",
    }
}

/// NetworkManager's `nm_utils_wpa_psk_valid`: 8 to 63 bytes, or 64 hex digits. `Update` applies it,
/// but `AddAndActivateConnection2` does not: it drops the current network, then finds no usable key.
pub(super) fn wpa_psk_valid(psk: &str) -> bool {
    match psk.len() {
        8..=63 => true,
        64 => psk.bytes().all(|byte| byte.is_ascii_hexdigit()),
        _ => false,
    }
}

/// Refuses what cannot join a new network of `security`, `None` when none is in range. NetworkManager
/// would find out only after leaving the current network.
///
/// ponytail: a wrong WEP key usually associates, then gets no address, so it reads as
/// "connection failed" and the profile stays until it is forgotten. Upgrade path: treat a WEP join
/// that gets no address as a rejected key.
pub(super) fn check_key(security: Option<Security>, psk: Option<&str>) -> Result<(), ConnectError> {
    match (security, psk) {
        (Some(Security::Other), _) => Err(ConnectError::NeedsMoreThanAKey),
        (Some(Security::Psk | Security::Sae | Security::Wep), None) => {
            Err(ConnectError::ImpossibleKey("a password is needed"))
        }
        (Some(Security::Psk) | None, Some(psk)) if !wpa_psk_valid(psk) => Err(ConnectError::ImpossibleKey(PSK_RULE)),
        // NetworkManager hashes a WEP key that is not 5 or 13 characters or 10 or 26 hex digits.
        (Some(Security::Wep), Some(key)) if key.len() > 64 => {
            Err(ConnectError::ImpossibleKey("password must be at most 64 characters"))
        }
        (Some(Security::Open | Security::Owe), Some(_)) => {
            Err(ConnectError::ImpossibleKey("this network takes no password"))
        }
        _ => Ok(()),
    }
}

pub(super) const PSK_RULE: &str = "password must be 8 to 63 characters";

/// The `network:connect(ssid, hidden)` intent plus `secure_submit` secret before zbus `Value`
/// wrapping, keeping this unit-testable without D-Bus. Empty means open (ADR-0029); non-empty
/// bytes must be UTF-8 for NM's string-valued `802-11-wireless-security.psk`, or fail as
/// [`ConnectError::InvalidSecret`] instead of being mangled.
pub(super) struct ConnectionIntent {
    pub(super) ssid: String,
    pub(super) hidden: bool,
    /// Scrubbed when the intent drops, on every path including an error return (ADR-0005), matching
    /// what [`connection_intent`]'s invalid-UTF-8 arm does for the bytes it rejects. This is the
    /// Supervisor, which never restarts, on a heap measured never to return its pages.
    ///
    /// It does not reach the copy `zbus` makes inside the `Value` [`build_connection_dict`] builds;
    /// that allocation is the D-Bus layer's and not ours to scrub, and is shorter-lived than this.
    pub(super) psk: Option<shared::Zeroizing<String>>,
    /// What a new profile names; `None` when no access point is in range to say.
    pub(super) security: Option<Security>,
}

/// Hand-written so a password cannot reach a log line through `{:?}`, following
/// `shared::SecureSubmit`'s `Debug`. The derive would have printed it in full.
impl std::fmt::Debug for ConnectionIntent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionIntent")
            .field("ssid", &self.ssid)
            .field("hidden", &self.hidden)
            .field("psk", &format_args!("{}", if self.psk.is_some() { "<redacted>" } else { "none" }))
            .finish()
    }
}

pub(super) fn connection_intent(ssid: &str, hidden: bool, secret: &[u8]) -> Result<ConnectionIntent, ConnectError> {
    let psk = if secret.is_empty() {
        None
    } else {
        match String::from_utf8(secret.to_vec()) {
            Ok(psk) => Some(shared::Zeroizing::new(psk)),
            Err(err) => {
                // Zeroize the invalid UTF-8 password copy before propagating (ADR-0005/ADR-0014).
                // Capture the message first because `into_bytes` consumes the error.
                let message = err.to_string();
                let mut bytes = err.into_bytes();
                bytes.zeroize();
                return Err(ConnectError::InvalidSecret(message));
            }
        }
    };
    Ok(ConnectionIntent { ssid: ssid.to_string(), hidden, psk, security: None })
}

/// Builds the minimal `AddAndActivateConnection2` dict for the SSID broadcast as `ssid`: security
/// only for a secured or Enhanced Open intent, and `hidden` only when `intent.hidden` is set.
pub(super) fn build_connection_dict<'a>(
    intent: &'a ConnectionIntent,
    ssid: &'a [u8],
) -> HashMap<&'a str, HashMap<&'a str, Value<'a>>> {
    let mut wireless: HashMap<&str, Value> =
        HashMap::from([("ssid", Value::new(ssid)), ("mode", Value::new("infrastructure"))]);
    if intent.hidden {
        wireless.insert("hidden", Value::new(true));
    }
    let mut dict = HashMap::from([
        (
            "connection",
            HashMap::from([("id", Value::new(intent.ssid.as_str())), ("type", Value::new("802-11-wireless"))]),
        ),
        ("802-11-wireless", wireless),
    ]);
    if let Some(psk) = &intent.psk {
        let (key_mgmt, key) = match intent.security {
            Some(Security::Sae) => ("sae", "psk"),
            Some(Security::Wep) => ("none", "wep-key0"),
            _ => ("wpa-psk", "psk"),
        };
        let security = HashMap::from([("key-mgmt", Value::new(key_mgmt)), (key, Value::new(psk.as_str()))]);
        dict.insert("802-11-wireless-security", security);
    } else if intent.security == Some(Security::Owe) {
        dict.insert("802-11-wireless-security", HashMap::from([("key-mgmt", Value::new("owe"))]));
    }
    dict
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_connection_dict_carries_the_ssid_and_only_the_security_and_hidden_flags_asked_for() {
        let intent = |ssid, hidden, secret: &[u8]| connection_intent(ssid, hidden, secret).unwrap();
        let (open, secured, hidden) =
            (intent("HomeWifi", false, &[]), intent("HomeWifi", false, b"hunter2"), intent("HiddenNet", true, &[]));
        fn dict(intent: &ConnectionIntent) -> HashMap<&str, HashMap<&str, Value<'_>>> {
            build_connection_dict(intent, intent.ssid.as_bytes())
        }
        let (open, secured, hidden) = (dict(&open), dict(&secured), dict(&hidden));
        assert!(!open.contains_key("802-11-wireless-security"));
        assert!(!open["802-11-wireless"].contains_key("hidden"));
        assert_eq!(Vec::<u8>::try_from(open["802-11-wireless"]["ssid"].clone()).unwrap(), b"HomeWifi".to_vec());

        let security = &secured["802-11-wireless-security"];
        assert_eq!(String::try_from(security["key-mgmt"].clone()).unwrap(), "wpa-psk");
        assert_eq!(String::try_from(security["psk"].clone()).unwrap(), "hunter2");

        assert!(bool::try_from(hidden["802-11-wireless"]["hidden"].clone()).unwrap());
    }

    #[test]
    fn a_new_profile_names_the_security_of_its_network() {
        for (security, expected) in [
            (None, ("wpa-psk", "psk")),
            (Some(Security::Psk), ("wpa-psk", "psk")),
            (Some(Security::Sae), ("sae", "psk")),
            (Some(Security::Wep), ("none", "wep-key0")),
        ] {
            let mut intent = connection_intent("home", false, b"hunter22").unwrap();
            intent.security = security;
            let dict = build_connection_dict(&intent, b"home");
            let (key_mgmt, key) = expected;
            let named = HashMap::from([("key-mgmt", Value::new(key_mgmt)), (key, Value::new("hunter22"))]);
            assert_eq!(dict["802-11-wireless-security"], named, "{security:?}");
        }
    }

    #[test]
    fn a_wep_key_is_at_most_64_bytes() {
        let refused = |len| check_key(Some(Security::Wep), Some(&"x".repeat(len))).is_err();
        assert_eq!([1, 64, 65].map(refused), [false, false, true]);
    }

    #[test]
    fn a_wpa_key_is_8_to_63_bytes_or_64_hex_digits() {
        let valid = ["hunter22", "pässwör", &"x".repeat(63), &"0aF".repeat(22)[..64]];
        let invalid = ["abc", "hunter2", &"x".repeat(64), &"a".repeat(65), &"é".repeat(32)];
        assert!(valid.into_iter().all(wpa_psk_valid));
        assert!(!invalid.into_iter().any(wpa_psk_valid));
    }

    #[test]
    fn debug_redacts_the_password_but_still_says_whether_there_is_one() {
        let secured = connection_intent("net", false, b"hunter2").unwrap();
        let rendered = format!("{secured:?}");
        assert!(!rendered.contains("hunter2"), "the password must not survive formatting: {rendered}");
        assert!(rendered.contains("<redacted>"), "but the field is still reported: {rendered}");
        assert!(rendered.contains("net"), "and everything that is not the password still prints");

        let open = connection_intent("net", false, b"").unwrap();
        assert!(format!("{open:?}").contains("none"), "an open network is distinguishable from a secured one");
    }
}
