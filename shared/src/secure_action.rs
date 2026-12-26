use serde::{Deserialize, Serialize};

use crate::capability::Capability;

/// Every destination a `textfield` `secure_submit` can address. The Renderer admits a Lua
/// `{ capability, action }` pair only through [`SecureAction::from_pair`] and the Supervisor
/// matches on this enum exhaustively, so a target one side accepts and the other drops cannot
/// compile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SecureAction {
    LockAuthenticate,
    NetworkConnect,
    NetworkVpnSecret,
    PolkitAuthenticate,
    SecretsStore,
    BluetoothPair,
    GreeterAuthenticate,
}

impl SecureAction {
    /// In the order a config error lists them.
    pub const ALL: [Self; 7] = [
        Self::LockAuthenticate,
        Self::NetworkConnect,
        Self::NetworkVpnSecret,
        Self::PolkitAuthenticate,
        Self::SecretsStore,
        Self::BluetoothPair,
        Self::GreeterAuthenticate,
    ];

    pub const fn capability(self) -> Capability {
        match self {
            Self::LockAuthenticate => Capability::Lock,
            Self::NetworkConnect | Self::NetworkVpnSecret => Capability::Network,
            Self::PolkitAuthenticate => Capability::Polkit,
            Self::SecretsStore => Capability::Secrets,
            Self::BluetoothPair => Capability::Bluetooth,
            Self::GreeterAuthenticate => Capability::Greeter,
        }
    }

    /// Whether the Renderer stamps the capability's current `request_id` on the field, so an answer
    /// never reaches a request that replaced the one it was typed for (ADR-0420).
    pub const fn binds_request(self) -> bool {
        matches!(self, Self::PolkitAuthenticate | Self::GreeterAuthenticate)
    }

    /// The Lua `action` spelling.
    pub const fn action(self) -> &'static str {
        match self {
            Self::LockAuthenticate | Self::PolkitAuthenticate | Self::GreeterAuthenticate => "authenticate",
            Self::NetworkConnect => "connect",
            Self::NetworkVpnSecret => "vpn_secret",
            Self::SecretsStore => "store",
            Self::BluetoothPair => "pair",
        }
    }

    /// Resolves a config's `{ capability, action }` strings, or `None` for a pair nothing routes.
    pub fn from_pair(capability: &str, action: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|target| target.capability().as_str() == capability && target.action() == action)
    }
}

/// `capability/action`, as config errors and logs spell a target.
impl std::fmt::Display for SecureAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.capability(), self.action())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_target_round_trips_through_its_lua_pair() {
        for target in SecureAction::ALL {
            assert_eq!(SecureAction::from_pair(target.capability().as_str(), target.action()), Some(target));
        }
        assert_eq!(SecureAction::from_pair("lock", "connect"), None);
        assert_eq!(SecureAction::NetworkVpnSecret.to_string(), "network/vpn_secret");
    }

    #[test]
    fn only_a_capability_that_publishes_a_request_id_binds_one() {
        let bound = SecureAction::ALL.into_iter().filter(|target| target.binds_request());
        assert_eq!(bound.collect::<Vec<_>>(), [SecureAction::PolkitAuthenticate, SecureAction::GreeterAuthenticate]);
    }
}
