//! Saved NetworkManager profiles for `mantle.network`: reading them, the saved-SSID cache,
//! `network_profiles`, `forget` and wired autoconnect.

use std::collections::HashMap;

use shared::state::network_profiles::{NetworkProfilesState, ProfileError, ProfileInfo};
use zbus::zvariant::OwnedObjectPath;

use super::devices::WifiDevice;
use super::proxies::{ACTIVE_STATE_ACTIVATED, ACTIVE_STATE_ACTIVATING, DeviceProxy, SettingsConnectionProxy};
use super::settings::{Settings, connection_wants_autoconnect, profile_matches_device, profile_ssid};
use super::{NetworkController, root_object_path, settings};
use crate::capabilities::bind;
use shared::{debug, warn};

/// `network_profiles`' sources: the walk's profiles by path, `(uuid, state)` per active connection,
/// and the last failed `_profile` action.
#[derive(Default)]
pub(super) struct Profiles {
    pub(super) list: Vec<(OwnedObjectPath, ProfileInfo)>,
    pub(super) active: Vec<(String, u32)>,
    pub(super) error: Option<ProfileError>,
}

impl Profiles {
    /// Whether `profile` is active, then activating.
    pub(super) fn activation(&self, profile: &ProfileInfo) -> (bool, bool) {
        let state = |wanted| self.active.iter().any(|(uuid, state)| *uuid == profile.uuid && *state == wanted);
        (state(ACTIVE_STATE_ACTIVATED), state(ACTIVE_STATE_ACTIVATING))
    }

    pub(super) fn snapshot(&self) -> NetworkProfilesState {
        let profiles = self
            .list
            .iter()
            .map(|(_, profile)| {
                let (active, activating) = self.activation(profile);
                ProfileInfo { active, activating, ..profile.clone() }
            })
            .collect();
        NetworkProfilesState { profiles, error: self.error.clone() }
    }
}

/// One saved profile: its path, proxy and settings.
pub(super) struct SavedProfile {
    pub(super) path: OwnedObjectPath,
    pub(super) connection: SettingsConnectionProxy<'static>,
    pub(super) settings: Settings,
}

impl NetworkController {
    /// Saved Wi-Fi profiles for `ssid`, with settings and the caller's log context.
    pub(super) async fn saved_profiles_for_ssid(&self, ssid: &[u8], context: &str) -> Vec<SavedProfile> {
        let mut profiles = self.list_all_profiles(&format!("{context}({ssid:?})")).await;
        profiles.retain(|profile| profile_ssid(&profile.settings).is_some_and(|bytes| bytes == ssid));
        profiles
    }

    pub(super) async fn saved_profiles_for_device(
        &self,
        ssid: &[u8],
        wifi: &WifiDevice,
        hidden: bool,
    ) -> Vec<SavedProfile> {
        let mut profiles =
            self.read_profiles(wifi.device.available_connections().await.unwrap_or_default(), "connect").await;
        profiles.retain(|profile| profile_ssid(&profile.settings).is_some_and(|bytes| bytes == ssid));
        if !profiles.is_empty() {
            return profiles;
        }
        let in_range = self.access_point(&wifi.id, &String::from_utf8_lossy(ssid)).is_some();
        if !hidden && in_range {
            return profiles;
        }
        let mac = wifi.wireless.perm_hw_address().await.ok();
        profiles = self.saved_profiles_for_ssid(ssid, "connect").await;
        profiles.retain(|profile| profile_matches_device(&profile.settings, &wifi.id, mac.as_deref()));
        profiles
    }

    /// Every saved profile. Unreadable profiles are logged under `context` and skipped.
    async fn list_all_profiles(&self, context: &str) -> Vec<SavedProfile> {
        let paths = match self.settings.list_connections().await {
            Ok(paths) => paths,
            Err(err) => {
                debug!("{context} failed to list connections: {err}");
                return Vec::new();
            }
        };
        self.read_profiles(paths, context).await
    }

    /// Binds and reads each profile at `paths`. Unreadable profiles are logged under `context` and
    /// skipped.
    pub(super) async fn read_profiles(&self, paths: Vec<OwnedObjectPath>, context: &str) -> Vec<SavedProfile> {
        let reads = paths.into_iter().map(|path| async move {
            let connection = match bind::<SettingsConnectionProxy>(&self.connection, path.clone()).await {
                Ok(connection) => connection,
                Err(err) => {
                    debug!("{context} failed to bind connection {path}: {err}");
                    return None;
                }
            };
            match connection.get_settings().await {
                Ok(settings) => Some(SavedProfile { path, connection, settings }),
                Err(err) => {
                    debug!("{context} failed to read settings for {path}: {err}");
                    None
                }
            }
        });
        futures_util::future::join_all(reads).await.into_iter().flatten().collect()
    }

    /// Replaces the saved-SSID and `network_profiles` caches with one `ListConnections` walk.
    pub(super) async fn refresh_profiles(&self) {
        let (mut ssids, mut list) = (HashMap::new(), Vec::new());
        for profile in self.list_all_profiles("saved profiles").await {
            if let Some(ssid) = profile_ssid(&profile.settings) {
                ssids.insert(profile.path.clone(), ssid);
            }
            if let Some(info) = settings::project(&profile.settings) {
                list.push((profile.path, info));
            }
        }
        list.sort_by(|a, b| a.1.id.cmp(&b.1.id));
        *self.saved_ssids.lock().expect("mutex poisoned") = ssids;
        self.profiles.lock().expect("mutex poisoned").list = list;
    }

    /// Re-reads the one profile NetworkManager reported `Updated` into the same caches.
    pub(super) async fn refresh_profile(&self, path: OwnedObjectPath) {
        let Some(profile) = self.read_profiles(vec![path.clone()], "updated profile").await.pop() else { return };
        let settings = &profile.settings;
        let mut ssids = self.saved_ssids.lock().expect("mutex poisoned");
        match profile_ssid(settings) {
            Some(ssid) => ssids.insert(path.clone(), ssid),
            None => ssids.remove(&path),
        };
        drop(ssids);
        let mut profiles = self.profiles.lock().expect("mutex poisoned");
        profiles.list.retain(|(listed, _)| *listed != path);
        profiles.list.extend(settings::project(settings).map(|info| (path, info)));
        profiles.list.sort_by(|a, b| a.1.id.cmp(&b.1.id));
    }

    /// Re-reads which profiles are active, after an activation changed.
    pub(super) async fn read_profile_activity(&self) {
        match self.active_connections().await {
            Ok(active) => {
                let active = active.into_iter().map(|(_, uuid, state)| (uuid, state)).collect();
                self.profiles.lock().expect("mutex poisoned").active = active;
            }
            // Kept, and read again on the next rebuild, rather than marking every profile inactive.
            Err(_) => self.activity.store(true, std::sync::atomic::Ordering::Relaxed),
        }
    }

    /// Sends `network_profiles` under its lock, so two pushes cannot land out of order.
    pub(super) fn push_profiles(&self) {
        let profiles = self.profiles.lock().expect("mutex poisoned");
        let _ = self.profile_states.send(profiles.snapshot());
    }

    /// Deletes every connection profile matching `ssid`.
    pub async fn forget(&self, ssid: &str) {
        let Ok(raw) = self.resolve_ssid(ssid).inspect_err(|refusal| warn!("forget({ssid:?}): {refusal}")) else {
            return;
        };
        for profile in self.saved_profiles_for_ssid(&raw, "forget").await {
            if let Err(err) = profile.connection.delete().await {
                warn!("forget({ssid:?}) failed to delete profile {}: {err}", profile.path);
            }
        }
    }

    pub(super) async fn activate_autoconnect_profile(&self, device: &DeviceProxy<'_>, device_path: &OwnedObjectPath) {
        let profile = match self.find_autoconnect_profile(device).await {
            Ok(profile) => profile,
            Err(err) => {
                debug!("failed to inspect connections for ethernet device {device_path}: {err}");
                return;
            }
        };
        let Some(conn_path) = profile else {
            // No profile exists; D-Bus cannot create one here (ADR-0029).
            return;
        };
        if let Err(err) = self.nm.activate_connection(&conn_path, device_path, &root_object_path()).await {
            warn!("failed to activate ethernet profile {conn_path} on {device_path}: {err}");
        }
    }

    /// ponytail: reads every profile the device lists before picking; a wired port lists one or two.
    /// NetworkManager's own pick: the highest priority, then the latest used.
    async fn find_autoconnect_profile(&self, device: &DeviceProxy<'_>) -> zbus::Result<Option<OwnedObjectPath>> {
        let profiles = self.read_profiles(device.available_connections().await?, "autoconnect").await;
        Ok(profiles
            .into_iter()
            .filter(|profile| connection_wants_autoconnect(&profile.settings))
            .min_by_key(|profile| {
                let connection = profile.settings.get("connection");
                let priority = settings::read::<i32>(connection, "autoconnect-priority").unwrap_or(0);
                std::cmp::Reverse((priority, settings::read::<u64>(connection, "timestamp").unwrap_or(0)))
            })
            .map(|profile| profile.path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::network::connect::tests::{AvailableProfiles, attempting};
    use crate::capabilities::network::devices::EthernetDevice;
    use crate::capabilities::network::tests::{Nm, SavedProfile, owned};
    use crate::capabilities::test_support::within;

    /// NetworkManager lists a device's profiles by path, so the order says nothing.
    #[tokio::test]
    async fn turning_ethernet_on_takes_the_highest_priority_then_the_latest_used_profile() {
        const ETH0: &str = "/org/freedesktop/NetworkManager/Devices/3";
        let path = |path: String| OwnedObjectPath::try_from(path).unwrap();
        // Autoconnect, priority, timestamp.
        let profiles = [(true, Some(-999), 90u64), (true, None, 10), (true, Some(0), 20), (false, Some(5), 99)];
        let paths: Vec<_> =
            (1..=profiles.len()).map(|n| path(format!("/org/freedesktop/NetworkManager/Settings/{n}"))).collect();
        let (calls, mut asked) = tokio::sync::mpsc::unbounded_channel();
        let (controller, _events, _peer) = attempting(|mut peer| {
            for (path, (autoconnect, priority, timestamp)) in paths.iter().zip(profiles) {
                let mut connection =
                    HashMap::from([("autoconnect".into(), owned(autoconnect)), ("timestamp".into(), owned(timestamp))]);
                connection.extend(priority.map(|priority: i32| ("autoconnect-priority".into(), owned(priority))));
                let settings = HashMap::from([("connection".into(), connection)]);
                peer = peer.serve_at(path.clone(), SavedProfile(calls.clone(), settings, 0, Vec::new()))?;
            }
            peer.serve_at("/org/freedesktop/NetworkManager", Nm(calls, None))?
                .serve_at(ETH0, AvailableProfiles(paths.clone()))
        })
        .await;
        let eth0 = path(ETH0.into());
        let device = bind(&controller.connection, eth0.clone()).await.unwrap();
        let wired = bind(&controller.connection, eth0.clone()).await.unwrap();
        controller.devices.lock().unwrap().ethernet.push(EthernetDevice { device, wired, path: eth0 });
        within(controller.set_ethernet_enabled(true)).await;
        let expected = format!("/org/freedesktop/NetworkManager ActivateConnection({}, {ETH0}, /)", paths[2]);
        assert_eq!(asked.try_recv().ok(), Some(expected));
    }
}
