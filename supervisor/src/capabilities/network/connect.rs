//! `network:connect`: the join attempt, from its prompt to its saved key.
//! `intent.rs` shapes a join intent into NetworkManager's dict.
use std::collections::HashMap;

use shared::{Zeroize, debug, warn};

use super::activation::{ACTIVATION_CEILING, activation_verdict, reasons_on};
use super::devices::WifiDevice;
use super::intent::{
    ConnectError, ConnectionIntent, PSK_RULE, build_connection_dict, check_key, connection_intent, wpa_psk_valid,
};
use super::join::InFlight;
use super::proxies::SettingsConnectionProxy;
use super::scan::Security;
use super::settings::{merge_psk, read};
use super::{NetworkController, NetworkSignal, PendingNetworkConnect, root_object_path};
use crate::capabilities::bind;

impl NetworkController {
    pub(super) fn pending_wifi(&self, pending: &PendingNetworkConnect) -> Option<WifiDevice> {
        self.wifi(Some(&pending.device_id)).filter(|wifi| Some(&wifi.device_path) == pending.device_path.as_ref())
    }

    /// Decides whether a stashed `network:connect` can complete or needs a password.
    ///
    /// Saved profiles and open APs connect without a key. Unknown security prompts for one.
    /// Hidden SSIDs have unknown security. No key joins an enterprise network, so its refusal needs
    /// no prompt. Activation checks profiles again after the prompt.
    pub async fn resolve_connect_intent(&self) {
        let Some(pending) = self.pending_intent() else {
            return;
        };
        let (Some(wifi), Ok(ssid)) = (self.pending_wifi(&pending), &pending.ssid_bytes) else {
            if let Some(pending) = self.take_current_intent(&pending) {
                self.connect(pending, shared::Zeroizing::new(Vec::new())).await;
            }
            return;
        };
        let saved = !self.saved_profiles_for_device(ssid, &wifi, pending.hidden).await.is_empty();
        // Unknown AP security takes the password branch.
        let secure = pending.hidden || self.access_point(&pending.device_id, &pending.ssid).is_none_or(|ap| ap.secure);
        let enterprise = matches!(self.security(&wifi.id, ssid, false), Some((Security::Other, _)));
        if !saved && secure && !enterprise {
            debug!("connect {:?}: saved={saved} secure={secure}, asking for a password", pending.ssid);
            self.request_password(&pending);
            return;
        }
        debug!("connect {:?}: saved={saved} secure={secure}, connecting directly", pending.ssid);
        // A later click may have replaced the intent during the profile read.
        if let Some(pending) = self.take_current_intent(&pending) {
            self.connect(pending, shared::Zeroizing::new(Vec::new())).await;
        }
    }

    /// Clears the current join before stopping its NM activation. A late acceptance sees the
    /// advanced attempt ID and stops itself instead.
    pub fn abort_connect(&self) {
        let aborted = self.join.lock().expect("mutex poisoned").abort();
        let Some(in_flight) = aborted else { return };
        debug!("the join in flight was aborted");
        let _ = self.events.send(NetworkSignal::Changed);
        if let Some(in_flight) = in_flight {
            let controller = self.clone();
            crate::task::spawn(async move { controller.stop(&in_flight).await });
        }
    }

    /// Deletes a profile this join created; otherwise deactivates its connection.
    pub(super) async fn stop(&self, in_flight: &InFlight) {
        let result = match &in_flight.created {
            Some(created) => match bind::<SettingsConnectionProxy>(&self.connection, created.clone()).await {
                Ok(connection) => connection.delete().await,
                Err(err) => Err(err),
            },
            None => self.nm.deactivate_connection(&in_flight.active).await,
        };
        if let Err(err) = result {
            warn!("failed to stop the join {}: {err}", in_flight.active);
        }
    }

    /// Saves a typed key only after NM accepts the join.
    ///
    /// ponytail: a rejected or aborted key stays in memory, shadowing the good one, until NM
    /// restarts or a later key is accepted. `ReloadConnections` would drop it, but polkit asks
    /// `auth_admin_keep` for it. Upgrade path: restore the old key from `GetSecrets`.
    async fn save_typed_key(&self, in_flight: &InFlight) {
        let Some(profile) = &in_flight.unsaved else { return };
        let result = match bind::<SettingsConnectionProxy>(&self.connection, profile.clone()).await {
            Ok(connection) => connection.save().await,
            Err(err) => Err(err),
        };
        if let Err(err) = result {
            warn!("failed to save the accepted key for {profile}: {err}");
        }
    }

    /// Owns the secret in `Zeroizing` so cancellation before activation drops it safely.
    pub async fn connect(&self, pending: PendingNetworkConnect, secret: shared::Zeroizing<Vec<u8>>) {
        let Some(attempt) = self.begin_connect(&pending) else { return };
        let result = self.connect_inner(&pending, &secret).await;
        // Drop plaintext before reporting the result.
        drop(secret);
        match result {
            // NM accepted the request, not completed it; the activation reports the verdict.
            Ok(in_flight) if self.accept(attempt, &in_flight) => {
                self.watch_activation(attempt, in_flight, pending);
            }
            Ok(in_flight) => self.stop(&in_flight).await,
            Err(err) => {
                warn!("connect(ssid={:?}) failed: {err}", pending.ssid);
                let ask_password = matches!(err, ConnectError::ImpossibleKey(_));
                self.finish_connect(attempt, &pending, Some(err.to_string()), ask_password);
            }
        }
    }

    /// Reopens the prompt on a rejected key, except for 802.1X, which takes no typed PSK.
    fn watch_activation(
        &self,
        attempt: u64,
        in_flight: InFlight,
        pending: PendingNetworkConnect,
    ) -> tokio::task::JoinHandle<()> {
        let controller = self.clone();
        crate::task::spawn(async move {
            let wifi = controller.pending_wifi(&pending);
            // ponytail: subscribed after `ActivateConnection`, so a failure before it loses its reason.
            // Upgrade path: subscribe in `connect_inner`, as `activate_profile` does.
            let outcome = async {
                match (&wifi, controller.device_changes().await) {
                    (Some(wifi), Ok(changes)) => {
                        let reasons = reasons_on(changes, vec![wifi.device_path.clone()]);
                        controller.activation_outcome(&in_flight.active, reasons).await
                    }
                    (Some(_), Err(err)) => {
                        warn!("failed to watch the join {}: {err}", in_flight.active);
                        Err(None)
                    }
                    (None, _) => Err(None),
                }
            };
            let outcome = tokio::time::timeout(ACTIVATION_CEILING, outcome).await.ok();
            let (activated, timed_out) = (matches!(outcome, Some(Ok(()))), outcome.is_none());
            let (error, rejected_key) = activation_verdict(outcome);
            let ask_password = rejected_key
                && match (controller.pending_wifi(&pending), &pending.ssid_bytes) {
                    (Some(wifi), Ok(ssid)) => !controller
                        .saved_profiles_for_device(ssid, &wifi, pending.hidden)
                        .await
                        .iter()
                        .any(|profile| profile.settings.contains_key("802-1x")),
                    _ => false,
                };
            // Before the prompt returns, or the next key would reuse this profile.
            if rejected_key && in_flight.created.is_some() && controller.release(attempt) {
                controller.stop(&in_flight).await;
            }
            // A superseded attempt must not persist its key; whatever superseded it stopped it.
            if !controller.finish_connect(attempt, &pending, error, ask_password) {
                return;
            }
            if activated {
                controller.save_typed_key(&in_flight).await;
            } else if timed_out && let Err(err) = controller.nm.deactivate_connection(&in_flight.active).await {
                // Deactivated, not deleted: a profile it created may hold the right key.
                warn!("failed to stop the timed-out join {}: {err}", in_flight.active);
            }
        })
    }

    async fn connect_inner(&self, pending: &PendingNetworkConnect, secret: &[u8]) -> Result<InFlight, ConnectError> {
        let wifi =
            self.pending_wifi(pending).ok_or_else(|| ConnectError::UnknownWifiDevice(pending.device_id.clone()))?;
        let ssid = pending.ssid_bytes.as_deref().map_err(|message| ConnectError::Ssid(message))?;
        let mut intent = connection_intent(&pending.ssid, pending.hidden, secret)?;
        let result = self.activate_intent(&mut intent, ssid, &wifi).await;
        // Dicts borrow this plaintext PSK and are consumed now, so zeroize it explicitly
        // (ADR-0005/ADR-0014) rather than relying on Drop.
        if let Some(psk) = intent.psk.as_mut() {
            psk.zeroize();
        }
        result
    }

    /// Reuses a saved profile; NM would otherwise create duplicates for the same SSID. Refuses
    /// an impossible key first (see [`check_key`]).
    async fn activate_intent(
        &self,
        intent: &mut ConnectionIntent,
        ssid: &[u8],
        wifi: &WifiDevice,
    ) -> Result<InFlight, ConnectError> {
        let Some(saved) = self.saved_profiles_for_device(ssid, wifi, intent.hidden).await.into_iter().next() else {
            let (security, access_point) = self.security(&wifi.id, ssid, intent.psk.is_some()).unzip();
            check_key(security, intent.psk.as_ref().map(|psk| psk.as_str()))?;
            intent.security = security;
            let access_point = access_point.flatten().unwrap_or_else(|| root_object_path().into());
            let dict = build_connection_dict(intent, ssid);
            let (created, active, _) =
                self.nm.add_and_activate_connection2(dict, &wifi.device_path, &access_point, HashMap::new()).await?;
            return Ok(InFlight { active, created: Some(created), unsaved: None });
        };

        // Keep a corrected key in memory until activation succeeds.
        // ponytail: this stages the profile as read above, so an `update_profile` landing between the
        // read and this write is reverted; the user applies the edit again. Upgrade path: send the
        // read's `version-id` with an in-memory `Update2`, or take a `profile_turn` around both.
        let unsaved = match intent.psk.as_ref().and_then(|psk| Some((psk, merge_psk(&saved.settings, psk)?))) {
            Some((psk, merged)) => {
                // SAE and WEP, the others `merge_psk` takes, have no such rule.
                let key_mgmt = read::<String>(saved.settings.get("802-11-wireless-security"), "key-mgmt");
                if !matches!(key_mgmt.as_deref(), Some("sae" | "none")) && !wpa_psk_valid(psk) {
                    return Err(ConnectError::ImpossibleKey(PSK_RULE));
                }
                saved.connection.update_unsaved(merged).await?;
                Some(saved.path.clone())
            }
            None => None,
        };
        let active = self.nm.activate_connection(&saved.path, &wifi.device_path, &root_object_path()).await?;
        Ok(InFlight { active, created: None, unsaved })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use tokio::sync::mpsc::UnboundedReceiver;
    use zbus::zvariant::OwnedObjectPath;

    use super::*;
    use crate::capabilities::network::NetworkState;
    use crate::capabilities::network::join::JoinState;
    use crate::capabilities::network::proxies::{
        ACTIVE_STATE_ACTIVATED, ACTIVE_STATE_ACTIVATING, DeviceProxy, NetworkManagerProxy, SettingsProxy, WirelessProxy,
    };
    use crate::capabilities::network::scan::ApReading;
    use crate::capabilities::network::scan::tests::{reading, secured, weak};
    use crate::capabilities::network::tests::{Refused, SavedProfile, home, owned};
    use crate::capabilities::network::vpn::tests::FakeActive;
    use crate::capabilities::test_support::{p2p_pair_serving, poll_until, within};

    /// A controller bound to a peer serving what `serve` installs.
    pub(crate) async fn attempting<F>(
        serve: F,
    ) -> (NetworkController, UnboundedReceiver<NetworkSignal>, zbus::Connection)
    where
        F: FnOnce(zbus::connection::Builder<'static>) -> zbus::Result<zbus::connection::Builder<'static>>,
    {
        let (connection, peer) = p2p_pair_serving(serve).await;
        let (events, receiver) = tokio::sync::mpsc::unbounded_channel();
        let controller = NetworkController {
            nm: NetworkManagerProxy::new(&connection).await.expect("binding makes no call"),
            settings: SettingsProxy::new(&connection).await.expect("binding makes no call"),
            connection,
            devices: Arc::default(),
            access_points: Arc::default(),
            saved_ssids: Arc::default(),
            state: Arc::new(Mutex::new(NetworkState::default())),
            join: Arc::default(),
            vpn: Arc::default(),
            profiles: Arc::default(),
            profile_writes: Arc::default(),
            nm_owner: Arc::default(),
            activity: Arc::default(),
            profile_states: tokio::sync::mpsc::unbounded_channel().0,
            events,
        };
        (controller, receiver, peer)
    }

    /// One saved profile for raw SSID bytes, counting each `Save` and `Delete`.
    struct FakeProfile(&'static [u8], Arc<AtomicUsize>);

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Settings.Connection")]
    impl FakeProfile {
        async fn save(&self) {
            self.1.fetch_add(1, Ordering::SeqCst);
        }

        async fn delete(&self) {
            self.1.fetch_add(1, Ordering::SeqCst);
        }

        fn get_settings(&self) -> HashMap<String, HashMap<String, zbus::zvariant::OwnedValue>> {
            HashMap::from([(
                "802-11-wireless".into(),
                HashMap::from([("ssid".into(), crate::capabilities::network::tests::owned(self.0.to_vec()))]),
            )])
        }
    }

    pub(crate) struct AvailableProfiles(pub(crate) Vec<OwnedObjectPath>);

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Device")]
    impl AvailableProfiles {
        #[zbus(property)]
        fn available_connections(&self) -> Vec<OwnedObjectPath> {
            self.0.clone()
        }
    }

    pub(crate) struct ListedProfiles(pub(crate) Vec<OwnedObjectPath>);

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Settings")]
    impl ListedProfiles {
        fn list_connections(&self) -> Vec<OwnedObjectPath> {
            self.0.clone()
        }

        /// Looks among the listed paths a `SavedProfile` serves.
        async fn get_connection_by_uuid(
            &self,
            #[zbus(object_server)] server: &zbus::ObjectServer,
            uuid: &str,
        ) -> Result<OwnedObjectPath, Refused> {
            for path in &self.0 {
                let Ok(profile) = server.interface::<_, SavedProfile>(path.as_ref()).await else { continue };
                let listed = profile.get().await.1.get("connection").and_then(|section| section.get("uuid")).cloned();
                if listed.and_then(|value| String::try_from(value).ok()).as_deref() == Some(uuid) {
                    return Ok(path.clone());
                }
            }
            Err(Refused::InvalidConnection(format!("no connection {uuid}")))
        }
    }

    pub(crate) async fn wifi(controller: &NetworkController, id: &str, path: OwnedObjectPath) -> WifiDevice {
        WifiDevice {
            id: id.into(),
            device: bind::<DeviceProxy>(&controller.connection, path.clone()).await.unwrap(),
            wireless: bind::<WirelessProxy>(&controller.connection, path.clone()).await.unwrap(),
            device_path: path,
        }
    }

    /// Adds wlan0 at [`DEVICE`].
    async fn add_wlan0(controller: &NetworkController) {
        let device = wifi(controller, "wlan0", OwnedObjectPath::try_from(DEVICE).unwrap()).await;
        controller.devices.lock().unwrap().wifi.push(device);
    }

    /// Holds a scan of `readings` on wlan0, as the last rebuild read them.
    fn hold(controller: &NetworkController, readings: impl IntoIterator<Item = ApReading>) {
        let path = |n| OwnedObjectPath::try_from(format!("/org/freedesktop/NetworkManager/AccessPoint/{n}")).unwrap();
        let held = readings.into_iter().enumerate().map(|(n, reading)| (path(n), reading)).collect();
        controller.access_points.lock().unwrap().insert("wlan0".into(), held);
    }

    /// What Lua would read of `join`.
    fn overlaid(join: &Mutex<JoinState>) -> NetworkState {
        let mut state = NetworkState::default();
        join.lock().unwrap().overlay(&mut state);
        state
    }

    #[tokio::test]
    async fn forget_deletes_only_the_profiles_for_its_ssid() {
        const HOME: &str = "/org/freedesktop/NetworkManager/Settings/1";
        const CAFE: &str = "/org/freedesktop/NetworkManager/Settings/2";
        const OTHER: &str = "/org/freedesktop/NetworkManager/Settings/3";
        let (home, cafe, other) = (Arc::default(), Arc::default(), Arc::default());
        let (controller, _receiver, _peer) = attempting(|peer| {
            peer.serve_at(HOME, FakeProfile(b"home", Arc::clone(&home)))?
                .serve_at(CAFE, FakeProfile(b"caf\xe9", Arc::clone(&cafe)))?
                .serve_at(OTHER, FakeProfile(b"caf\xe8", Arc::clone(&other)))?
                .serve_at(
                    "/org/freedesktop/NetworkManager/Settings",
                    ListedProfiles([HOME, CAFE, OTHER].map(|path| OwnedObjectPath::try_from(path).unwrap()).to_vec()),
                )
        })
        .await;

        controller.forget("home").await;

        let counts = || [&home, &cafe, &other].map(|calls| calls.load(Ordering::SeqCst));
        assert_eq!(counts(), [1, 0, 0]);
        // Two Latin-1 SSIDs read the same in Lua; the row in range says which one is meant.
        hold(&controller, [reading(b"caf\xe9")]);
        controller.forget("caf\u{FFFD}").await;
        assert_eq!(counts(), [1, 1, 0], "only the row's own network is forgotten");
        hold(&controller, [reading(b"caf\xe9"), reading(b"caf\xe8")]);
        controller.forget("caf\u{FFFD}").await;
        assert_eq!(counts(), [1, 1, 0], "a name two rows share forgets neither");
    }

    /// Stashes `pending` and begins it, as a password submission does.
    pub(crate) fn begun(
        controller: &NetworkController,
        pending: PendingNetworkConnect,
    ) -> (PendingNetworkConnect, u64) {
        let mut join = controller.join.lock().unwrap();
        join.stash(pending);
        let current = join.pending().unwrap();
        let pending = join.take_current(&current).unwrap();
        let attempt = join.begin(&pending).unwrap();
        (pending, attempt)
    }

    pub(crate) fn home_on(device: &str) -> PendingNetworkConnect {
        PendingNetworkConnect {
            attempt: 0,
            ssid: "home".into(),
            ssid_bytes: Ok(b"home".to_vec()),
            hidden: false,
            device_id: "wlan0".into(),
            device_path: Some(OwnedObjectPath::try_from(device).unwrap()),
        }
    }

    /// NetworkManager recording each profile `AddAndActivateConnection2` creates: its SSID bytes, its
    /// `key-mgmt` and the access point named beside it.
    struct CreatingNm(Arc<Mutex<Vec<Created>>>);

    type Created = (Vec<u8>, Option<String>, String);

    #[zbus::interface(name = "org.freedesktop.NetworkManager")]
    impl CreatingNm {
        fn add_and_activate_connection2(
            &self,
            connection: HashMap<String, HashMap<String, zbus::zvariant::OwnedValue>>,
            _device: OwnedObjectPath,
            ap: OwnedObjectPath,
            _options: HashMap<String, zbus::zvariant::OwnedValue>,
        ) -> (OwnedObjectPath, OwnedObjectPath, HashMap<String, zbus::zvariant::OwnedValue>) {
            let ssid = connection["802-11-wireless"]["ssid"].clone();
            let security = connection.get("802-11-wireless-security");
            let key_mgmt = crate::capabilities::network::settings::read(security, "key-mgmt");
            self.0.lock().unwrap().push((Vec::<u8>::try_from(ssid).unwrap(), key_mgmt, ap.to_string()));
            let path = OwnedObjectPath::try_from(ACTIVE).unwrap();
            (path.clone(), path, HashMap::new())
        }
    }

    #[tokio::test]
    async fn a_non_utf8_ssid_joins_as_its_own_network_beside_one_named_the_same() {
        const OTHER: &str = "/org/freedesktop/NetworkManager/Settings/8";
        let created = Arc::default();
        let nm = CreatingNm(Arc::clone(&created));
        let (controller, _receiver, _peer) = attempting(|peer| {
            peer.serve_at("/org/freedesktop/NetworkManager", nm)?
                .serve_at(OTHER, FakeProfile(b"caf\xe8", Arc::default()))?
                .serve_at(DEVICE, AvailableProfiles(vec![OwnedObjectPath::try_from(OTHER).unwrap()]))
        })
        .await;
        add_wlan0(&controller).await;
        let state = || overlaid(&controller.join);
        let settled = || {
            let state = state();
            (state.password_ssid.is_some() || state.connect_error.is_some()).then_some(state)
        };

        // `caf\xe8` is saved and offered, but the row in range is the unsaved `caf\xe9`.
        hold(&controller, [secured(b"caf\xe9", Security::Psk)]);
        controller.stash_connect_intent("caf\u{FFFD}".into(), false, Some("wlan0"));
        assert_eq!(poll_until(settled).await.password_ssid.as_deref(), Some("caf\u{FFFD}"), "the unsaved one asks");
        let pending = controller.take_prompted_intent().unwrap();
        within(controller.connect(pending, shared::Zeroizing::new(b"hunter22".to_vec()))).await;
        let expected = [(b"caf\xe9".to_vec(), Some("wpa-psk".to_string()), "/".to_string())];
        assert_eq!(*created.lock().unwrap(), expected, "a new profile has its own bytes");

        for (held, refusal) in
            [(&[][..], "network not found"), (&[&b"caf\xe9"[..], b"caf\xe8"][..], "several networks share this name")]
        {
            hold(&controller, held.iter().map(|ssid| reading(ssid)));
            controller.stash_connect_intent("caf\u{FFFD}".into(), false, Some("wlan0"));
            let failed = poll_until(|| state().connect_error).await;
            assert_eq!(failed.message, refusal);
        }
        assert_eq!(created.lock().unwrap().len(), 1, "no profile with guessed or mangled bytes");

        // Enhanced Open takes no key, but NetworkManager matches it only to a profile that says so.
        hold(&controller, [secured(b"cafe", Security::Owe)]);
        controller.stash_connect_intent("cafe".into(), false, Some("wlan0"));
        poll_until(settled).await;
        let pending = controller.take_prompted_intent().unwrap();
        within(controller.connect(pending, shared::Zeroizing::new(Vec::new()))).await;
        assert_eq!(created.lock().unwrap()[1], (b"cafe".to_vec(), Some("owe".to_string()), "/".to_string()));
    }

    /// Types `key` into a fresh `home` prompt, then returns the state the join left.
    async fn type_key(controller: &NetworkController, key: &str) -> NetworkState {
        {
            let mut join = controller.join.lock().unwrap();
            join.stash(home_on(DEVICE));
            let pending = join.pending().unwrap();
            assert!(join.request_password(&pending));
        }
        retype_key(controller, key).await
    }

    async fn retype_key(controller: &NetworkController, key: &str) -> NetworkState {
        let pending = controller.take_prompted_intent().expect("the prompt is up");
        within(controller.connect(pending, shared::Zeroizing::new(key.as_bytes().to_vec()))).await;
        overlaid(&controller.join)
    }

    #[tokio::test]
    async fn an_impossible_key_asks_again_without_reaching_networkmanager() {
        const LENGTH: Option<&str> = Some("password must be 8 to 63 characters");
        const NEEDED: Option<&str> = Some("a password is needed");
        const NONE_TAKEN: Option<&str> = Some("this network takes no password");
        let refusal = |state: NetworkState| {
            let refusal = state.connect_error.map(|error| error.message);
            assert_eq!(state.password_ssid.is_some(), refusal.is_some(), "a refused key is asked for again");
            refusal
        };
        let created = Arc::default();
        let nm = CreatingNm(Arc::clone(&created));
        let (controller, _receiver, _peer) = attempting(|peer| {
            peer.serve_at("/org/freedesktop/NetworkManager", nm)?.serve_at(DEVICE, AvailableProfiles(vec![]))
        })
        .await;
        add_wlan0(&controller).await;
        let asked = || std::mem::take(&mut *created.lock().unwrap());
        let ap = |security| secured(b"home", security);
        use Security::{Open, Other, Owe, Psk, Sae, Wep};
        // In range, then what "abc" and an empty key get: a refusal, or a profile with this `key-mgmt`.
        // None in range stands for a hidden network.
        for (range, short, empty) in [
            (vec![Psk], Err(LENGTH), Err(NEEDED)),
            (vec![Other, Psk], Err(LENGTH), Err(NEEDED)),
            (vec![Psk, Open], Err(LENGTH), Ok(None)),
            (vec![], Err(LENGTH), Ok(None)),
            (vec![Sae], Ok(Some("sae")), Err(NEEDED)),
            (vec![Sae, Psk], Err(LENGTH), Err(NEEDED)),
            (vec![Wep], Ok(Some("none")), Err(NEEDED)),
            (vec![Open], Err(NONE_TAKEN), Ok(None)),
            (vec![Open, Owe], Err(NONE_TAKEN), Ok(Some("owe"))),
        ] {
            hold(&controller, range.iter().map(|security| ap(*security)));
            for (key, expected) in [("abc", short), ("", empty)] {
                let refusal = refusal(type_key(&controller, key).await);
                let key_mgmt = asked().pop().map(|(_, key_mgmt, _)| key_mgmt);
                let got = key_mgmt.as_ref().map(|name| name.as_deref()).ok_or(refusal.as_deref());
                assert_eq!(got, expected, "{key:?} {range:?}");
            }
        }
        hold(&controller, [ap(Psk)]);
        assert_eq!(refusal(type_key(&controller, "abc").await).as_deref(), LENGTH);
        retype_key(&controller, "hunter22").await;
        assert_eq!(asked().len(), 1, "the same prompt takes a valid key");

        // NetworkManager would check `wpa-psk` against the WPA3-only one, and refuse it.
        hold(&controller, [weak(ap(Psk)), ap(Psk), weak(ap(Psk)), ap(Sae), ap(Other)]);
        type_key(&controller, "hunter22").await;
        assert!(asked()[0].2.ends_with("/AccessPoint/1"), "a network with both names the strongest that takes WPA-PSK");

        const PROFILE: &str = "/org/freedesktop/NetworkManager/Settings/9";
        for (key_mgmt, expected) in [(None, true), (Some("wpa-psk"), true), (Some("sae"), false), (Some("none"), false)]
        {
            let mut settings = home();
            if let Some(key_mgmt) = key_mgmt {
                let security = HashMap::from([("key-mgmt".into(), owned(key_mgmt))]);
                settings.insert("802-11-wireless-security".into(), security);
            }
            let profile = SavedProfile(tokio::sync::mpsc::unbounded_channel().0, settings, 0, Vec::new());
            let (controller, _receiver, _peer) = attempting(|peer| {
                peer.serve_at(PROFILE, profile)?
                    .serve_at(DEVICE, AvailableProfiles(vec![OwnedObjectPath::try_from(PROFILE).unwrap()]))
            })
            .await;
            add_wlan0(&controller).await;
            let state = type_key(&controller, "abc").await;
            if !expected {
                // The fake has no `UpdateUnsaved`, so its refusal shows the key arrived.
                assert!(state.connect_error.as_ref().unwrap().message.contains("UpdateUnsaved"), "{state:?}");
                continue;
            }
            assert_eq!(refusal(state).as_deref(), LENGTH, "{key_mgmt:?}");
        }
    }

    /// A key alone cannot join one, so asking for it would only delay the refusal.
    #[tokio::test]
    async fn a_new_enterprise_network_is_refused_without_a_prompt() {
        let created = Arc::default();
        let nm = CreatingNm(Arc::clone(&created));
        let (controller, _receiver, _peer) = attempting(|peer| {
            peer.serve_at("/org/freedesktop/NetworkManager", nm)?.serve_at(DEVICE, AvailableProfiles(vec![]))
        })
        .await;
        add_wlan0(&controller).await;
        for (range, asks) in [(vec![Security::Other], false), (vec![Security::Other, Security::Psk], true)] {
            hold(&controller, range.iter().map(|security| secured(b"home", *security)));
            controller.join.lock().unwrap().stash(home_on(DEVICE));
            within(controller.resolve_connect_intent()).await;
            let state = overlaid(&controller.join);
            assert_eq!(state.password_ssid.is_some(), asks, "{range:?}");
            let refusal = state.connect_error.map(|error| error.message);
            let expected = "this network needs more than a password, which is not supported";
            assert_eq!(refusal.as_deref(), (!asks).then_some(expected), "{range:?}");
        }
        assert!(created.lock().unwrap().is_empty(), "NetworkManager was not asked");
    }

    #[tokio::test]
    async fn only_an_activated_join_saves_its_typed_key() {
        const PROFILE: &str = "/org/freedesktop/NetworkManager/Settings/9";
        const ACCEPTED: &str = "/org/freedesktop/NetworkManager/ActiveConnection/2";
        let saves = Arc::default();
        let (controller, _receiver, _peer) = attempting(|peer| {
            peer.serve_at(ACTIVE, RejectedKey)?
                .serve_at(ACCEPTED, FakeActive { state: ACTIVE_STATE_ACTIVATED, then: None })?
                .serve_at(PROFILE, FakeProfile(b"home", Arc::clone(&saves)))
        })
        .await;
        add_wlan0(&controller).await;

        for (active, expected, prompt) in [(ACTIVE, 0, Some("home")), (ACCEPTED, 1, None)] {
            let (pending, attempt) = begun(&controller, home_on(DEVICE));
            let in_flight = InFlight {
                active: OwnedObjectPath::try_from(active).unwrap(),
                created: None,
                unsaved: Some(OwnedObjectPath::try_from(PROFILE).unwrap()),
            };
            within(controller.watch_activation(attempt, in_flight, pending)).await.unwrap();
            assert_eq!(saves.load(Ordering::SeqCst), expected, "a rejected key is never saved");
            let state = overlaid(&controller.join);
            assert_eq!(state.password_ssid.as_deref(), prompt, "only a rejected key asks again");
        }
    }

    /// The profile a join created; sends whether the join had already settled when it is deleted.
    struct CreatedProfile(Arc<Mutex<JoinState>>, tokio::sync::mpsc::UnboundedSender<bool>);

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Settings.Connection")]
    impl CreatedProfile {
        fn delete(&self) {
            self.1.send(overlaid(&self.0).connecting_ssid.is_none()).unwrap();
        }
    }

    /// Any other failure may have had the right key.
    #[tokio::test]
    async fn only_a_rejected_key_deletes_the_profile_its_join_created() {
        const PROFILE: &str = "/org/freedesktop/NetworkManager/Settings/9";
        const GONE: &str = "/org/freedesktop/NetworkManager/ActiveConnection/2";
        let (controller, _receiver, peer) = attempting(|peer| peer.serve_at(ACTIVE, RejectedKey)).await;
        let (deleted, mut deletes) = tokio::sync::mpsc::unbounded_channel();
        peer.object_server().at(PROFILE, CreatedProfile(Arc::clone(&controller.join), deleted)).await.unwrap();
        add_wlan0(&controller).await;

        let created = Some(OwnedObjectPath::try_from(PROFILE).unwrap());
        for (active, superseded, expected) in [(GONE, false, None), (ACTIVE, true, None), (ACTIVE, false, Some(false))]
        {
            let (pending, attempt) = begun(&controller, home_on(DEVICE));
            let in_flight = InFlight {
                active: OwnedObjectPath::try_from(active).unwrap(),
                created: created.clone(),
                unsaved: None,
            };
            assert!(controller.accept(attempt, &in_flight));
            if superseded {
                // Whatever supersedes a join deletes its profile through `stop`.
                controller.join.lock().unwrap().stash(home_on(DEVICE));
            }
            within(controller.watch_activation(attempt, in_flight, pending)).await.unwrap();
            assert_eq!(deletes.try_recv().ok(), expected, "{active}, superseded: {superseded}");
        }
        let state = overlaid(&controller.join);
        assert_eq!(state.password_ssid.as_deref(), Some("home"));
        assert_eq!(state.connect_error.unwrap().message, "wrong password");

        peer.object_server().at(GONE, FakeActive { state: ACTIVE_STATE_ACTIVATING, then: None }).await.unwrap();
        let (pending, attempt) = begun(&controller, home_on(DEVICE));
        let in_flight = InFlight { active: OwnedObjectPath::try_from(GONE).unwrap(), created, unsaved: None };
        assert!(controller.accept(attempt, &in_flight));
        tokio::time::pause();
        controller.watch_activation(attempt, in_flight, pending).await.unwrap();
        assert_eq!(overlaid(&controller.join).connect_error.unwrap().message, "connection timed out");
        assert!(deletes.try_recv().is_err(), "a timed-out join keeps its profile");
    }

    #[tokio::test]
    async fn nm_available_profile_wins_over_another_saved_profile() {
        const FIRST: &str = "/org/freedesktop/NetworkManager/Settings/1";
        const CHOSEN: &str = "/org/freedesktop/NetworkManager/Settings/2";
        let (controller, _receiver, _peer) = attempting(|peer| {
            peer.serve_at(FIRST, FakeProfile(b"caf\xe9", Arc::default()))?
                .serve_at(CHOSEN, FakeProfile(b"caf\xe9", Arc::default()))?
                .serve_at(
                    "/org/freedesktop/NetworkManager/Settings",
                    ListedProfiles(vec![
                        OwnedObjectPath::try_from(FIRST).unwrap(),
                        OwnedObjectPath::try_from(CHOSEN).unwrap(),
                    ]),
                )?
                .serve_at(DEVICE, AvailableProfiles(vec![OwnedObjectPath::try_from(CHOSEN).unwrap()]))
        })
        .await;
        let path = OwnedObjectPath::try_from(DEVICE).unwrap();
        let wifi = wifi(&controller, "wlan0", path).await;
        let profiles = controller.saved_profiles_for_device(b"caf\xe9", &wifi, false).await;
        assert_eq!(profiles.iter().map(|profile| profile.path.as_str()).collect::<Vec<_>>(), [CHOSEN]);
    }

    const ACTIVE: &str = "/org/freedesktop/NetworkManager/ActiveConnection/1";

    const DEVICE: &str = "/org/freedesktop/NetworkManager/Devices/4";

    /// An activation whose `State` read queues, ahead of its reply, what NM emits for a rejected key:
    /// device FAILED(NO_SECRETS), device DISCONNECTED(NONE), then the activation's DEACTIVATED.
    struct RejectedKey;

    #[zbus::interface(name = "org.freedesktop.NetworkManager.Connection.Active")]
    impl RejectedKey {
        #[zbus(property)]
        async fn state(&self, #[zbus(connection)] connection: &zbus::Connection) -> u32 {
            let device = "org.freedesktop.NetworkManager.Device";
            for body in [(120u32, 50u32, 7u32), (30, 120, 0)] {
                connection.emit_signal(None::<&str>, DEVICE, device, "StateChanged", &body).await.unwrap();
            }
            let active = "org.freedesktop.NetworkManager.Connection.Active";
            connection.emit_signal(None::<&str>, ACTIVE, active, "StateChanged", &(4u32, 3u32)).await.unwrap();
            1
        }
    }
}
