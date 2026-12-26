//! Capability actions: the `(action, [arguments])` a config call sends, decoded into its
//! capability's enum. Both binaries decode (ADR-0291): the Renderer to raise at the config line,
//! the Supervisor because the Renderer is untrusted (ADR-0114).

mod catalog;

pub use catalog::*;
use serde::de::DeserializeOwned;
use serde_json::Value;

pub use crate::capability::check;

struct Invocation<'a>(&'a str, &'a [Value]);
struct Arguments<'a>(&'a [Value]);

/// Hands out the arguments in order; a failing one's error leads with `argument N: `, which the
/// Renderer reads back to name the slot.
struct Positional<'a>(std::iter::Enumerate<std::slice::Iter<'a, Value>>);

impl<'de> serde::de::SeqAccess<'de> for Positional<'de> {
    type Error = serde_json::Error;
    fn next_element_seed<T: serde::de::DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Self::Error> {
        let Some((index, value)) = self.0.next() else { return Ok(None) };
        let at = |err| serde::de::Error::custom(format_args!("argument {}: {err}", index + 1));
        seed.deserialize(value).map(Some).map_err(at)
    }
}

impl<'de> serde::de::EnumAccess<'de> for Invocation<'de> {
    type Error = serde_json::Error;
    type Variant = Arguments<'de>;
    fn variant_seed<S: serde::de::DeserializeSeed<'de>>(
        self,
        seed: S,
    ) -> Result<(S::Value, Self::Variant), Self::Error> {
        use serde::de::IntoDeserializer;
        let Invocation(action, mut arguments) = self;
        // Lua sends a trailing `nil` as `null`: an omitted argument, not an extra one.
        while let [rest @ .., Value::Null] = arguments {
            arguments = rest;
        }
        Ok((seed.deserialize(action.into_deserializer())?, Arguments(arguments)))
    }
}

impl<'de> serde::de::VariantAccess<'de> for Arguments<'de> {
    type Error = serde_json::Error;
    fn unit_variant(self) -> Result<(), Self::Error> {
        match self.0.len() {
            0 => Ok(()),
            n => Err(serde::de::Error::invalid_length(n, &"0 elements")),
        }
    }
    fn newtype_variant_seed<T: serde::de::DeserializeSeed<'de>>(self, _: T) -> Result<T::Value, Self::Error> {
        Err(serde::de::Error::custom("an action names its fields"))
    }
    fn tuple_variant<V: serde::de::Visitor<'de>>(self, _: usize, visitor: V) -> Result<V::Value, Self::Error> {
        let mut seq = Positional(self.0.iter().enumerate());
        let decoded = visitor.visit_seq(&mut seq)?;
        match seq.0.len() {
            0 => Ok(decoded),
            left => Err(too_many(self.0.len(), left)),
        }
    }
    fn struct_variant<V: serde::de::Visitor<'de>>(
        self,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.tuple_variant(0, visitor)
    }
}

/// Apart from `tuple_variant`, which every action enum compiles again.
#[cold]
#[inline(never)]
fn too_many(given: usize, left: usize) -> serde_json::Error {
    serde::de::Error::invalid_length(given, &&*format!("{} elements", given - left))
}

/// Decodes `action` and its positional `arguments` into `A`'s variant (ADR-0037). Serde owns the
/// accepted spellings and argument types; `supervisor/src/stubs.rs` generates Lua from the same enum.
pub fn decode<A: DeserializeOwned>(action: &str, arguments: &[Value]) -> Result<A, serde_json::Error> {
    A::deserialize(serde::de::value::EnumAccessDeserializer::new(Invocation(action, arguments)))
}

/// A list that may be omitted or `nil`; mlua sends an empty Lua table as `{}`.
fn lua_list<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: DeserializeOwned,
{
    match <Option<Value> as serde::Deserialize>::deserialize(deserializer)? {
        None => Ok(Vec::new()),
        Some(Value::Object(map)) if map.is_empty() => Ok(Vec::new()),
        Some(value) => serde_json::from_value(value).map_err(serde::de::Error::custom),
    }
}

/// A list that replaces a stored one: an absent key keeps it (`None`), `{}` clears it.
fn replacing_list<'de, D, T>(deserializer: D) -> Result<Option<Vec<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: DeserializeOwned,
{
    lua_list(deserializer).map(Some)
}

/// NetworkManager's `connection.autoconnect-priority` range.
fn priority<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<i32>, D::Error> {
    let value = <i32 as serde::Deserialize>::deserialize(deserializer)?;
    if (-999..=999).contains(&value) {
        Ok(Some(value))
    } else {
        Err(serde::de::Error::custom("expected a priority from -999 to 999"))
    }
}

fn ipv4<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<IpEdit>, D::Error> {
    ip_edit(deserializer, false)
}

fn ipv6<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<IpEdit>, D::Error> {
    ip_edit(deserializer, true)
}

/// An [`IpEdit`] whose addresses are literals of its own family, with prefixes in range; `None` if empty.
fn ip_edit<'de, D: serde::Deserializer<'de>>(deserializer: D, v6: bool) -> Result<Option<IpEdit>, D::Error> {
    let edit = <IpEdit as serde::Deserialize>::deserialize(deserializer)?;
    let (family, bits) = if v6 { ("IPv6", 128) } else { ("IPv4", 32) };
    if !v6 && matches!(edit.method, Some(IpMethod::Dhcp | IpMethod::Ignore)) {
        return Err(serde::de::Error::custom("\"dhcp\" and \"ignore\" are IPv6 methods"));
    }
    let address = |text: &str| text.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_ipv6() == v6);
    for text in edit.addresses.iter().flatten() {
        let prefixed = text.split_once('/').is_some_and(|(ip, prefix)| {
            address(ip)
                && prefix.bytes().all(|b| b.is_ascii_digit())
                && prefix.parse::<u8>().is_ok_and(|p| (1..=bits).contains(&p))
        });
        if !prefixed {
            return Err(serde::de::Error::custom(format!("{text:?} is not an {family} address/prefix")));
        }
    }
    for text in edit.dns.iter().flatten().chain(edit.gateway.iter().filter(|gateway| !gateway.is_empty())) {
        if !address(text) {
            return Err(serde::de::Error::custom(format!("{text:?} is not an {family} address")));
        }
    }
    Ok(Some(edit).filter(|edit| *edit != IpEdit::default()))
}

/// `{ NAME = "value", OTHER = false }` as set (`Some`) and unset (`None`) pairs. A name that is empty or holds
/// `=` or NUL, or a NUL value, fails the spawn; refusing it here puts the error on the config's call.
fn env_overrides<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<(String, Option<String>)>, D::Error> {
    use serde::de::Error;
    let map = <std::collections::BTreeMap<String, Value> as serde::Deserialize>::deserialize(deserializer)?;
    map.into_iter()
        .map(|(name, value)| {
            if name.is_empty() || name.contains(['=', '\0']) {
                return Err(Error::custom(format!("env name {name:?} is empty or holds `=` or NUL")));
            }
            match value {
                Value::String(text) if text.contains('\0') => {
                    Err(Error::custom(format!("env {name}: value holds NUL")))
                }
                Value::String(text) => Ok((name, Some(text))),
                Value::Bool(false) => Ok((name, None)),
                _ => Err(Error::custom(format!("env {name}: expected a string, or false to unset"))),
            }
        })
        .collect()
}

/// A string argument used as a key, where empty would name nothing.
fn non_empty<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let value = <String as serde::Deserialize>::deserialize(deserializer)?;
    if value.is_empty() { Err(serde::de::Error::custom("expected a non-empty string")) } else { Ok(value) }
}

fn some_non_empty<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    non_empty(deserializer).map(Some)
}

fn absolute<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let path = <String as serde::Deserialize>::deserialize(deserializer)?;
    if path.starts_with('/') { Ok(path) } else { Err(serde::de::Error::custom("expected an absolute path")) }
}

fn absolute_or_empty<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let path = <String as serde::Deserialize>::deserialize(deserializer)?;
    if path.is_empty() || path.starts_with('/') {
        Ok(path)
    } else {
        Err(serde::de::Error::custom("expected an absolute path or \"\""))
    }
}

fn absolute_all<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    let paths = <Vec<String> as serde::Deserialize>::deserialize(deserializer)?;
    if paths.iter().all(|path| path.starts_with('/')) {
        Ok(paths)
    } else {
        Err(serde::de::Error::custom("expected absolute paths"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wire stays `(action, [arguments])`; each case is a coercion the hand parsers once got
    /// wrong or a Lua marshalling quirk a config really sends.
    #[test]
    fn a_command_decodes_positionally_into_its_typed_variant_or_says_why_not() {
        use serde_json::json;

        fn decode<A: DeserializeOwned + std::fmt::Debug>(action: &str, arguments: Value) -> Result<String, String> {
            let Value::Array(arguments) = arguments else { panic!("arguments are a list") };
            super::decode::<A>(action, &arguments).map(|a| format!("{a:?}")).map_err(|e| e.to_string())
        }

        for (decoded, expected) in [
            (decode::<NetworkAction>("scan", json!([])), Ok("Scan")),
            (decode::<NetworkAction>("scan", json!([null])), Ok("Scan")),
            (decode::<NetworkAction>("scan", json!([1])), Err("invalid length 1, expected 0 elements")),
            (
                decode::<NetworkAction>("connect", json!(["Home", true])),
                Ok(r#"Connect { ssid: "Home", hidden: true }"#),
            ),
            (decode::<NetworkAction>("connect", json!([1, true])), Err("argument 1: invalid type")),
            (decode::<NetworkAction>("connect", json!(["Home"])), Err("invalid length 1")),
            (decode::<NetworkAction>("connect", json!(["Home", true, 3])), Err("invalid length 3")),
            (decode::<NetworkAction>("unlock", json!([])), Err("unknown variant")),
            // Lua has one number type, so `1` is a volume.
            (decode::<AudioAction>("set_volume", json!([59, 1])), Ok("SetVolume { id: 59, volume: 1.0 }")),
            (decode::<NotificationsAction>("invoke_action", json!([7, ""])), Err("non-empty")),
            (
                decode::<ProcessesAction>("start", json!(["rec", "true", {}])),
                Ok(r#"Start { name: "rec", cmd: "true", args: [] }"#),
            ),
            (decode::<FoldersAction>("watch", json!(["/walls", {"jpg": true}])), Err("invalid type")),
            (decode::<FoldersAction>("unwatch", json!(["walls"])), Err("absolute")),
            (
                decode::<ApplicationsAction>("launch", json!(["a", {"env": {"B": "1", "A": false}}])),
                Ok(r#"Launch { id: "a", opts: LaunchOpts { env: [("A", None), ("B", Some("1"))] } }"#),
            ),
            (decode::<ApplicationsAction>("launch", json!(["a", {"env": {"A=B": "1"}}])), Err("empty or holds")),
            (decode::<ApplicationsAction>("launch", json!(["a", {"env": {"A": "x\u{0}"}}])), Err("NUL")),
            (decode::<ApplicationsAction>("launch", json!(["a", {"env": {"A": true}}])), Err("expected a string")),
            (decode::<ApplicationsAction>("launch", json!(["a", {"envs": {}}])), Err("unknown field")),
            (decode::<ClockAction>("configure", json!([{"intervall": 60}])), Err("unknown field")),
            (decode::<SysinfoAction>("configure", json!([{"cpu": 1}])), Err("unknown field")),
            (decode::<UpdatesAction>("configure", json!([{"interval": 60, "AUR": true}])), Err("unknown field")),
            // A Lua `nil` value arrives as a missing argument and means delete.
            (
                decode::<StorageAction>("set", json!(["/s.json", "theme"])),
                Ok(r#"Set { path: "/s.json", key: "theme", value: Null }"#),
            ),
            // Relative would resolve against the Supervisor's working directory (ADR-0136).
            (decode::<StorageAction>("set", json!(["s.json", "theme", 1])), Err("absolute")),
            // The Supervisor ignored these two silently; now the call raises in the config.
            (
                decode::<NotificationsAction>("set_sound", json!(["low", ""])),
                Ok(r#"SetSound { urgency: Low, path: "" }"#),
            ),
            (decode::<NotificationsAction>("set_sound", json!(["low", "a.ogg"])), Err("absolute")),
            (decode::<AndroidConnectAction>("send_files", json!(["phone", ["/a.txt", "b.txt"]])), Err("absolute")),
            (
                decode::<NetworkAction>(
                    "update_profile",
                    json!(["u", {"ipv4": {"dns": {}, "addresses": ["10.0.0.2/24"]}}]),
                ),
                Ok(
                    r#"UpdateProfile { uuid: "u", edit: ProfileEdit { autoconnect: None, autoconnect_priority: None, metered: None, ipv4: Some(IpEdit { method: None, addresses: Some(["10.0.0.2/24"]), gateway: None, dns: Some([]), dns_search: None, ignore_auto_dns: None }), ipv6: None } }"#,
                ),
            ),
            (decode::<NetworkAction>("update_profile", json!(["u", {"ipv4": {"dns": ["::1"]}}])), Err("IPv4 address")),
            (
                decode::<NetworkAction>("update_profile", json!(["u", {"ipv4": {"addresses": ["10.0.0.2/33"]}}])),
                Err("prefix"),
            ),
            (
                decode::<NetworkAction>("update_profile", json!(["u", {"ipv4": {"addresses": ["10.0.0.2/0"]}}])),
                Err("prefix"),
            ),
            (
                decode::<NetworkAction>("update_profile", json!(["u", {"autoconnect_priority": 1000}])),
                Err("-999 to 999"),
            ),
            (
                decode::<NetworkAction>("update_profile", json!(["u", {"autoconnect_priority": -999}])),
                Ok(
                    r#"UpdateProfile { uuid: "u", edit: ProfileEdit { autoconnect: None, autoconnect_priority: Some(-999), metered: None, ipv4: None, ipv6: None } }"#,
                ),
            ),
            (
                decode::<NetworkAction>("update_profile", json!(["u", {"ipv4": {"method": "dhcp"}}])),
                Err("IPv6 methods"),
            ),
            (decode::<NetworkAction>("activate_profile", json!(["u", ""])), Err("non-empty")),
        ] {
            match (&decoded, expected) {
                (Ok(got), Ok(want)) => assert_eq!(got, want),
                (Err(got), Err(want)) => assert!(got.contains(want), "{got:?} does not mention {want:?}"),
                _ => panic!("decoded {decoded:?}, expected {expected:?}"),
            }
        }
    }
}
