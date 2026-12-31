//! Scanning and the deduplicated `available_networks` list.

use std::collections::{HashMap, HashSet};

use shared::{debug, warn};
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

use super::proxies::{
    AP_FLAGS_PRIVACY, AP_SEC_KEY_MGMT, AP_SEC_KEY_MGMT_OWE, AP_SEC_KEY_MGMT_OWE_TM, AP_SEC_KEY_MGMT_PSK,
    AP_SEC_KEY_MGMT_SAE,
};
use super::{AccessPointInfo, NetworkController, NetworkSignal};
use crate::capabilities::properties_proxy;

/// How many deduplicated APs [`dedup_and_top20`] keeps.
const MAX_AVAILABLE_NETWORKS: usize = 20;

/// Frequency band, or `None` outside the three Wi-Fi ranges.
pub(super) fn resolve_band(freq_mhz: u32) -> Option<&'static str> {
    match freq_mhz {
        2400..=2500 => Some("2.4 GHz"),
        4900..=5900 => Some("5 GHz"),
        5925..=7125 => Some("6 GHz"),
        _ => None,
    }
}

/// Keeps the strongest reading per SSID and any reading's `active` flag. Active and saved SSIDs
/// outrank signal strength; SSID breaks ties across unordered map values.
/// ponytail: more than 20 saved SSIDs still truncate; exempt saved rows to lift this ceiling.
pub(super) fn dedup_and_top20(aps: Vec<AccessPointInfo>) -> Vec<AccessPointInfo> {
    let mut best: HashMap<String, AccessPointInfo> = HashMap::new();
    for ap in aps {
        best.entry(ap.ssid.clone())
            .and_modify(|existing| {
                let active = existing.active || ap.active;
                if ap.strength > existing.strength {
                    *existing = ap.clone();
                }
                existing.active = active;
            })
            .or_insert(ap);
    }
    let mut deduped: Vec<AccessPointInfo> = best.into_values().collect();
    deduped.sort_by(|left, right| {
        right
            .active
            .cmp(&left.active)
            .then(right.saved.cmp(&left.saved))
            .then(right.strength.cmp(&left.strength))
            .then_with(|| left.ssid.cmp(&right.ssid))
    });
    deduped.truncate(MAX_AVAILABLE_NETWORKS);
    deduped
}

/// How an access point lets a client in, which a new profile must name: NetworkManager takes a
/// network no access point matches for a hidden one, and leaves the current network to look for it.
/// Ordered by which one a join asks for when access points sharing a name differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Security {
    /// WPA-PSK, beside SAE or not. NetworkManager adds SAE itself where the adapter can.
    Psk,
    /// WPA3 only.
    Sae,
    Wep,
    /// Enterprise, or a login the engine does not know: a key alone does not get in.
    Other,
    /// Encrypted without a key, by Enhanced Open.
    Owe,
    /// Also the open half of an Enhanced Open transition pair, which NetworkManager moves to the
    /// encrypted half itself.
    Open,
}

/// One access point's last `GetAll`, held between rebuilds.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ApReading {
    ssid: Vec<u8>,
    strength: u8,
    security: Security,
    band: &'static str,
}

impl ApReading {
    /// `None` without the SSID, strength or frequency; absent flags read as open.
    fn from_properties(mut all: HashMap<String, OwnedValue>) -> Option<Self> {
        fn take<T: TryFrom<OwnedValue>>(all: &mut HashMap<String, OwnedValue>, name: &str) -> Option<T> {
            all.remove(name).and_then(|value| T::try_from(value).ok())
        }
        let flag = |all: &mut HashMap<String, OwnedValue>, name| take::<u32>(all, name).unwrap_or(0);
        let (flags, wpa, rsn) = (flag(&mut all, "Flags"), flag(&mut all, "WpaFlags"), flag(&mut all, "RsnFlags"));
        let elements = wpa | rsn;
        let security = match elements & AP_SEC_KEY_MGMT {
            // Only WEP sets Privacy with neither element.
            0 if elements == 0 && flags & AP_FLAGS_PRIVACY != 0 => Security::Wep,
            0 if elements == 0 => Security::Open,
            AP_SEC_KEY_MGMT_OWE_TM => Security::Open,
            key_mgmt if key_mgmt & AP_SEC_KEY_MGMT_PSK != 0 => Security::Psk,
            key_mgmt if key_mgmt & AP_SEC_KEY_MGMT_SAE != 0 => Security::Sae,
            key_mgmt if key_mgmt & !AP_SEC_KEY_MGMT_OWE_TM == AP_SEC_KEY_MGMT_OWE => Security::Owe,
            _ => Security::Other,
        };
        Some(Self {
            ssid: take(&mut all, "Ssid")?,
            strength: take(&mut all, "Strength")?,
            band: resolve_band(take(&mut all, "Frequency")?).unwrap_or_default(),
            security,
        })
    }

    /// An AP row; the caller supplies the device's association state.
    fn info(&self, active: bool, saved_ssids: &HashSet<Vec<u8>>) -> AccessPointInfo {
        AccessPointInfo {
            saved: saved_ssids.contains(&self.ssid),
            ssid: String::from_utf8_lossy(&self.ssid).into_owned(),
            strength: self.strength,
            secure: !matches!(self.security, Security::Open | Security::Owe),
            band: self.band.to_string(),
            active,
        }
    }
}

/// One uncached `GetAll`: a cached proxy would subscribe to every in-range AP's `Strength`.
async fn read_access_point(connection: &zbus::Connection, path: &OwnedObjectPath) -> Option<ApReading> {
    let reply = async {
        properties_proxy(connection, "org.freedesktop.NetworkManager", path.clone())
            .await?
            .get_all(zbus::names::InterfaceName::from_static_str_unchecked(
                "org.freedesktop.NetworkManager.AccessPoint",
            ))
            .await
            .map_err(zbus::Error::from)
    };
    match reply.await {
        Ok(all) => ApReading::from_properties(all),
        Err(err) => {
            debug!("failed to read access point {path}: {err}");
            None
        }
    }
}

impl NetworkController {
    /// The raw SSID of the scan row Lua names `ssid`, lossily decoded. A name no row shows is taken
    /// as typed, as for a hidden network, unless it holds U+FFFD. Rows carry no other id, so a
    /// name two networks share is refused rather than guessed.
    pub(super) fn resolve_ssid(&self, ssid: &str) -> Result<Vec<u8>, &'static str> {
        let cache = self.access_points.lock().expect("mutex poisoned");
        let held = cache.values().flat_map(HashMap::values).map(|ap| &ap.ssid[..]);
        let named: Vec<&[u8]> = held.filter(|raw| String::from_utf8_lossy(raw) == ssid).collect();
        match named[..] {
            [] => (!ssid.contains(char::REPLACEMENT_CHARACTER)).then(|| ssid.into()).ok_or("network not found"),
            [first, ..] if named.iter().all(|raw| *raw == first) => Ok(first.to_vec()),
            _ => Err("several networks share this name"),
        }
    }

    /// The security a new profile for `ssid` on Wi-Fi device `id` asks for, with a typed key
    /// (`keyed`) or without, and the access point to name in the request. `None`: none in range.
    /// Without a key, an access point that needs none comes first.
    ///
    /// NetworkManager checks the profile against the first access point `wpa-psk` could join, which
    /// it counts WPA3-only ones among, then refuses it there. So a network with both names one that
    /// takes WPA-PSK. Naming one always would fail a join whose access point has just gone.
    pub(super) fn security(&self, id: &str, ssid: &[u8], keyed: bool) -> Option<(Security, Option<OwnedObjectPath>)> {
        let cache = self.access_points.lock().expect("mutex poisoned");
        let named: Vec<_> = cache.get(id)?.iter().filter(|(_, ap)| ap.ssid == ssid).collect();
        let kinds = || named.iter().map(|(_, ap)| ap.security);
        let keyless = kinds().filter(|kind| !keyed && *kind >= Security::Owe).min();
        let security = keyless.or_else(|| kinds().min())?;
        let split = security == Security::Psk && named.iter().any(|(_, ap)| ap.security == Security::Sae);
        let strongest =
            named.iter().filter(|(_, ap)| split && ap.security == security).max_by_key(|(_, ap)| ap.strength);
        Some((security, strongest.map(|(path, _)| (*path).clone())))
    }

    pub async fn scan_device(&self, id: Option<&str>) {
        let Some(wifi) = self.wifi(id) else {
            match id {
                Some(id) => warn!("scan_device({id:?}): Wi-Fi device is unavailable"),
                None => debug!("scan: no Wi-Fi device is available"),
            }
            return;
        };
        let _ = self.events.send(NetworkSignal::ScanStarted(wifi.id.clone()));
        if let Err(err) = wifi.wireless.request_scan(HashMap::new()).await {
            debug!("RequestScan failed on {}: {err}", wifi.id);
            // A refused scan never moves `LastScan`.
            let _ = self.events.send(NetworkSignal::ScanCompleted(wifi.id));
        }
    }

    /// Reads new and associated APs, or all APs after a scan, then deduplicates and caps at 20.
    pub(super) async fn build_available_networks(
        &self,
        wifi: &super::devices::WifiDevice,
        scanned: bool,
    ) -> Vec<AccessPointInfo> {
        let active_path = wifi.wireless.active_access_point().await.ok();
        let ap_paths = match wifi.wireless.get_access_points().await {
            Ok(paths) => paths,
            Err(err) => {
                warn!("failed to list access points: {err}");
                return Vec::new();
            }
        };

        // The lock goes around, not across, the reads: it is a plain mutex and reading awaits.
        let stale: Vec<&OwnedObjectPath> = {
            let cache = self.access_points.lock().expect("mutex poisoned");
            let held = cache.get(&wifi.id);
            ap_paths
                .iter()
                .filter(|path| {
                    scanned || active_path.as_ref() == Some(*path) || !held.is_some_and(|held| held.contains_key(*path))
                })
                .collect()
        };
        let readings =
            futures_util::future::join_all(stale.iter().map(|path| read_access_point(&self.connection, path))).await;

        let available = wifi.device.available_connections().await.unwrap_or_default();
        let saved_ssids: HashSet<Vec<u8>> = {
            let profiles = self.saved_ssids.lock().expect("mutex poisoned");
            available.iter().filter_map(|path| profiles.get(path).cloned()).collect()
        };
        let in_range: HashSet<&OwnedObjectPath> = ap_paths.iter().collect();
        let mut cache = self.access_points.lock().expect("mutex poisoned");
        let held = cache.entry(wifi.id.clone()).or_default();
        for (path, reading) in stale.into_iter().zip(readings) {
            match reading {
                Some(reading) => held.insert(path.clone(), reading),
                None => held.remove(path), // unreadable: skipped, and read again next time
            };
        }
        held.retain(|path, _| in_range.contains(path));
        let aps = ap_paths
            .iter()
            .filter_map(|path| Some(held.get(path)?.info(active_path.as_ref() == Some(path), &saved_ssids)));
        dedup_and_top20(aps.collect())
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A held reading for an open 2.4 GHz access point broadcasting `ssid`.
    pub(crate) fn reading(ssid: &[u8]) -> ApReading {
        ApReading { ssid: ssid.to_vec(), strength: 50, security: Security::Open, band: "2.4 GHz" }
    }

    pub(crate) fn secured(ssid: &[u8], security: Security) -> ApReading {
        ApReading { security, ..reading(ssid) }
    }

    pub(crate) fn weak(reading: ApReading) -> ApReading {
        ApReading { strength: 10, ..reading }
    }

    fn ap(ssid: &str, strength: u8) -> AccessPointInfo {
        AccessPointInfo {
            ssid: ssid.to_string(),
            strength,
            secure: false,
            band: "2.4 GHz".to_string(),
            active: false,
            saved: false,
        }
    }

    #[test]
    fn an_access_point_reads_from_one_get_all_and_needs_its_ssid_strength_and_frequency() {
        let all = |pairs: Vec<(&str, OwnedValue)>| pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        let reading = ApReading::from_properties(all(vec![
            ("Ssid", crate::capabilities::network::tests::owned(b"home".to_vec())),
            ("Strength", OwnedValue::from(62u8)),
            ("Frequency", OwnedValue::from(5180u32)),
            ("RsnFlags", OwnedValue::from(0x100u32)),
        ]))
        .unwrap();
        let mut saved = HashSet::new();
        saved.insert(b"home".to_vec());
        let info = reading.info(true, &saved);
        assert_eq!((info.ssid.as_str(), info.strength, info.band.as_str()), ("home", 62, "5 GHz"));
        assert!(info.secure && info.saved && info.active);

        let no_ssid = all(vec![("Strength", OwnedValue::from(62u8)), ("Frequency", OwnedValue::from(5180u32))]);
        assert_eq!(ApReading::from_properties(no_ssid), None, "skipped rather than listed nameless");
    }

    /// WPA-PSK counts from either element, beside SAE or not.
    #[test]
    fn flags_say_how_an_access_point_lets_a_client_in() {
        // Privacy, WPA flags, RSN flags
        let cases = [
            ((0u32, 0u32, 0u32), Security::Open),
            ((0, 0, 0x1000), Security::Open),
            ((1, 0, 0), Security::Wep),
            ((1, 0x144, 0x888), Security::Psk),
            ((1, 0x144, 0x188), Security::Psk),
            ((1, 0, 0x988), Security::Psk),
            ((1, 0, 0x588), Security::Psk),
            ((1, 0, 0x488), Security::Sae),
            ((1, 0, 0x888), Security::Owe),
            ((1, 0, 0x1888), Security::Owe),
            ((1, 0, 0x288), Security::Other),
            ((1, 0x244, 0x288), Security::Other),
            ((1, 0, 0x2088), Security::Other),
            ((1, 0, 0x4888), Security::Other),
            ((1, 0, 0x88), Security::Other),
        ];
        for ((privacy, wpa, rsn), expected) in cases {
            let properties = [
                ("Ssid", crate::capabilities::network::tests::owned(b"cafe".to_vec())),
                ("Strength", OwnedValue::from(62u8)),
                ("Frequency", OwnedValue::from(5180u32)),
                ("Flags", OwnedValue::from(privacy)),
                ("WpaFlags", OwnedValue::from(wpa)),
                ("RsnFlags", OwnedValue::from(rsn)),
            ];
            let properties = properties.into_iter().map(|(key, value)| (key.to_string(), value)).collect();
            let reading = ApReading::from_properties(properties).unwrap();
            assert_eq!(reading.security, expected, "privacy {privacy}, WPA {wpa:#x}, RSN {rsn:#x}");
            let keyless = matches!(expected, Security::Open | Security::Owe);
            assert_eq!(reading.info(false, &HashSet::new()).secure, !keyless, "{expected:?}");
        }
    }

    #[test]
    fn dedup_and_top20_keeps_strength_and_any_active_flag() {
        let result = dedup_and_top20(vec![ap("home", 40), ap("home", 90), ap("home", 60)]);
        assert_eq!(result, vec![ap("home", 90)]);
        let mut connected = ap("home", 58);
        connected.active = true;
        for (case, pair) in
            [("active last", [ap("home", 62), connected.clone()]), ("active first", [connected, ap("home", 62)])]
        {
            let merged = dedup_and_top20(pair.to_vec());
            assert_eq!((merged[0].strength, merged[0].active), (62, true), "{case}");
        }
    }

    #[test]
    fn dedup_and_top20_keeps_connected_and_saved_networks_above_stronger_neighbours() {
        let mut aps: Vec<AccessPointInfo> = (0..25).map(|i| ap(&format!("neighbour{i}"), 50 + i as u8)).collect();
        let mut connected = ap("home", 20);
        connected.active = true;
        aps.push(connected);
        let mut office = ap("office", 20);
        office.saved = true;
        aps.push(office);
        let merged = dedup_and_top20(aps);
        assert_eq!(merged.len(), 20);
        assert_eq!(merged[0].ssid, "home");
        assert!(merged[0].active);
        assert_eq!(merged[1].ssid, "office");
    }

    #[test]
    fn dedup_and_top20_caps_at_the_strongest_20_with_deterministic_ties() {
        let mut aps: Vec<AccessPointInfo> = (0..19).map(|i| ap(&format!("strong{i}"), 90)).collect();
        aps.insert(0, ap("weak", 1));
        aps.push(ap("zulu", 40));
        aps.push(ap("kilo", 40));
        let merged = dedup_and_top20(aps);
        assert_eq!(merged.len(), 20);
        assert_eq!(merged[19].ssid, "kilo");
        assert!(!merged.iter().any(|ap| ap.ssid == "weak" || ap.ssid == "zulu"));
    }
}
