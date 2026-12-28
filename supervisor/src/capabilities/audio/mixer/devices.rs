//! Audio devices for `mantle.audio`: sink and source names, icons and hardware routes, and the
//! profiles of ALSA and BlueZ cards.

pub use shared::state::audio::{AudioCard, AudioDevice, CardPort, CardProfile, PortDirection};

use std::collections::HashMap;

use pipewire::keys;

use super::PropsLookup;
use crate::capabilities::audio::{master, route};
use crate::capabilities::scale::percent_from_fraction;

/// What the mixer tracks for one bound ALSA or BlueZ device. Proxies live in `devices`, keeping this
/// plain test data like [`DeviceEntry`].
#[derive(Debug, Clone, Default)]
pub(super) struct Card {
    /// The address from a BlueZ card's name; `None` marks an ALSA card.
    pub(super) mac: Option<String>,
    /// `device.description`, else `device.nick`, else `device.name`.
    pub(super) name: String,
    /// The profiles from the last finished `EnumProfile`, keyed by index.
    pub(super) profiles: std::collections::BTreeMap<i32, CardProfile>,
    /// The index `Profile` reports.
    pub(super) active: Option<i32>,
    /// `EnumProfile` answers collected since the last `Profile` answer, swapped in when it arrives.
    pub(super) incoming: std::collections::BTreeMap<i32, CardProfile>,
    /// The ports from the last finished `EnumRoute`, keyed by index.
    pub(super) ports: std::collections::BTreeMap<i32, route::Port>,
    /// `EnumRoute` answers collected since the last `Profile` answer, which is asked after them.
    pub(super) incoming_ports: std::collections::BTreeMap<i32, route::Port>,
}

impl Card {
    /// Collects one `EnumProfile` answer.
    pub(super) fn enumerated(&mut self, profile: CardProfile) {
        self.incoming.insert(profile.index, profile);
    }

    /// Collects one `EnumRoute` answer.
    pub(super) fn enumerated_port(&mut self, port: route::Port) {
        self.incoming_ports.insert(port.index, port);
    }

    /// Ends an enumeration with its `Profile` answer, replacing the profile and port lists and making
    /// `index` active. Returns whether any changed, so re-enumerating the same card publishes nothing.
    pub(super) fn finish_enumeration(&mut self, index: i32) -> bool {
        let profiles = std::mem::take(&mut self.incoming);
        let ports = std::mem::take(&mut self.incoming_ports);
        let changed = profiles != self.profiles || ports != self.ports || self.active != Some(index);
        self.profiles = profiles;
        self.ports = ports;
        self.active = Some(index);
        changed
    }
}

/// Builds [`shared::state::audio::AudioState::cards`], ordered by device id for deterministic
/// publishes. A port is active when a route on one of its profile devices names it under the active
/// profile; a route left from the previous profile stays in `routes` but names a port outside it.
pub(super) fn card_list(
    cards: &HashMap<u32, Card>,
    routes: &HashMap<(u32, i32), route::ActiveRoute>,
) -> Vec<AudioCard> {
    let mut out: Vec<AudioCard> = cards
        .iter()
        .map(|(&device, card)| AudioCard {
            device,
            name: card.name.clone(),
            mac: card.mac.clone(),
            profiles: card.profiles.values().cloned().collect(),
            active: card.active,
            ports: card
                .ports
                .values()
                .map(|port| CardPort {
                    index: port.index,
                    name: port.name.clone(),
                    description: port.description.clone(),
                    port_type: port.port_type.clone(),
                    direction: if port.output { PortDirection::Output } else { PortDirection::Input },
                    available: port.available,
                    active: card.active.is_some_and(|profile| port.profiles.contains(&profile))
                        && port
                            .devices
                            .iter()
                            .any(|&on| routes.get(&(device, on)).is_some_and(|r| r.index == port.index)),
                    profiles: port.profiles.clone(),
                })
                .collect(),
        })
        .collect();
    out.sort_by_key(|card| card.device);
    out
}

/// Device routing name and display description; metadata routes by `node_name`.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct DeviceNames {
    pub(super) node_name: String,
    /// `object.serial`, which a `target.object` may name instead of `node_name`.
    pub(super) serial: Option<String>,
    pub(super) description: Option<String>,
    pub(super) icon: Option<String>,
    pub(super) bus: Option<String>,
    pub(super) form_factor: Option<String>,
}

impl DeviceNames {
    /// The display `name`, falling back to the routing name so an unnamed device remains
    /// selectable.
    fn display(&self) -> String {
        self.description.clone().unwrap_or_else(|| self.node_name.clone())
    }
}

/// Tracked `Audio/Sink` or `Audio/Source` data. PipeWire handles live in
/// `MixerState::nodes`, keeping this test-constructible. Both directions share the same `Props` and
/// `device.id`/`card.profile.device` shape; this machine's mic is `51`/`0`, speaker `51`/`7`.
#[derive(Debug, Clone, Default)]
pub(super) struct DeviceEntry {
    pub(super) names: DeviceNames,
    /// Last raw `Props`, or `None` before the first `param`; writes scale its channels and toggle its mute.
    pub(super) props: Option<master::RawSinkProps>,
    /// The card and profile device, or `None` for a virtual/null node. The volume is on its
    /// [`volume_route`](Self::volume_route).
    pub(super) route: Option<DeviceRoute>,
    /// `device.routes` is `0`, as on a card's Pro Audio profile: no `Route` will ever carry this
    /// node's volume, though it has a card and a profile device.
    pub(super) routeless: bool,
}

impl DeviceEntry {
    /// Where the volume and port live, or `None` when the node owns its volume. A routeless node
    /// must not match a `Route` the card's previous profile left behind.
    pub(super) fn volume_route(&self) -> Option<DeviceRoute> {
        self.route.filter(|_| !self.routeless)
    }

    pub(super) fn reported_props<'a>(
        &'a self,
        routes: &'a HashMap<(u32, i32), route::ActiveRoute>,
    ) -> Option<&'a master::RawSinkProps> {
        self.volume_route()
            .and_then(|route| routes.get(&(route.device_id, route.profile_device)))
            .and_then(|route| route.props.as_ref())
            .or(self.props.as_ref())
    }
}

/// Where a routed device's volume lives: `device_id` is the node's `device.id` global;
/// `profile_device` is `card.profile.device`, matching a `Route.device`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DeviceRoute {
    pub(super) device_id: u32,
    pub(super) profile_device: i32,
}

/// Builds a device array with `active` marked, ordered by registry id for deterministic publishes.
pub(super) fn device_list(
    entries: &HashMap<u32, DeviceEntry>,
    routes: &HashMap<(u32, i32), route::ActiveRoute>,
    active: Option<u32>,
) -> Vec<AudioDevice> {
    let mut list: Vec<AudioDevice> = entries
        .iter()
        .map(|(&id, entry)| {
            let props = entry.reported_props(routes);
            let measured = props.map(master::master_volume_from_props);
            AudioDevice {
                id,
                node_name: entry.names.node_name.clone(),
                name: entry.names.display(),
                active: active == Some(id),
                card: entry.route.map(|route| route.device_id),
                volume: measured.map(|m| percent_from_fraction(f64::from(m.volume))),
                muted: measured.is_some_and(|m| m.muted),
                balance: measured.and_then(|m| m.balance),
                icon: entry.names.icon.clone(),
                port: entry
                    .volume_route()
                    .and_then(|route| routes.get(&(route.device_id, route.profile_device))?.port.clone()),
                bus: entry.names.bus.clone(),
                form_factor: entry.names.form_factor.clone(),
                channels: props.and_then(master::channel_levels),
            }
        })
        .collect();
    list.sort_by_key(|device| device.id);
    list
}

/// Reads [`DeviceNames`] from `global` or `info` props; `None` if `node.name` is absent.
pub(super) fn device_names(props: &impl PropsLookup) -> Option<DeviceNames> {
    let hint = |key: &str| props.get_prop(key).map(str::to_string);
    Some(DeviceNames {
        node_name: props.get_prop(*keys::NODE_NAME)?.to_string(),
        serial: hint("object.serial"),
        // Live `pw-dump` shows both absent on streams and present on every sink/source.
        description: hint(*keys::NODE_DESCRIPTION).or_else(|| hint(*keys::NODE_NICK)),
        icon: hint(*keys::DEVICE_ICON_NAME),
        bus: hint(*keys::DEVICE_BUS),
        form_factor: hint(*keys::DEVICE_FORM_FACTOR),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Profile 2 routes device 7 to headphones; the mic route on device 0 is left from profile 1.
    #[test]
    fn a_port_is_active_when_a_route_of_the_active_profile_names_it() {
        let port = |index, profiles: Vec<i32>, device| route::Port {
            index,
            name: String::new(),
            description: String::new(),
            port_type: None,
            output: device == 7,
            available: true,
            profiles,
            devices: vec![device],
        };
        let card = Card {
            active: Some(2),
            ports: [port(3, vec![2], 7), port(4, vec![2], 7), port(5, vec![1], 0)]
                .into_iter()
                .map(|port| (port.index, port))
                .collect(),
            ..Card::default()
        };
        let routes = HashMap::from([
            ((51, 7), route::ActiveRoute { index: 3, port: None, props: None }),
            ((51, 0), route::ActiveRoute { index: 5, port: None, props: None }),
        ]);

        let cards = card_list(&HashMap::from([(51, card)]), &routes);

        let active: Vec<_> = cards[0].ports.iter().map(|port| (port.index, port.active)).collect();
        assert_eq!(active, [(3, true), (4, false), (5, false)]);
    }

    #[test]
    fn a_profile_enumeration_replaces_the_list_and_reports_only_a_change() {
        let profile = |index: i32, name: &str| CardProfile {
            index,
            name: name.to_string(),
            description: String::new(),
            codec: None,
            available: true,
            outputs: 1,
            inputs: 0,
        };
        let mut card = Card::default();

        card.enumerated(profile(1, "a2dp-sink-sbc"));
        card.enumerated(profile(2, "a2dp-sink-aac"));
        assert!(card.finish_enumeration(1));
        assert_eq!(card.profiles.keys().copied().collect::<Vec<_>>(), [1, 2]);

        card.enumerated(profile(2, "a2dp-sink-aac"));
        assert!(card.finish_enumeration(2));
        assert_eq!(card.profiles.keys().copied().collect::<Vec<_>>(), [2], "SBC left with the old list");
        assert_eq!(card.active, Some(2));

        // A volume step re-enumerates the same card; nothing changed, so nothing publishes.
        card.enumerated(profile(2, "a2dp-sink-aac"));
        assert!(!card.finish_enumeration(2));

        // A jack unplugged changes only a port's availability, which publishes.
        let port = |available| route::Port {
            index: 3,
            name: "analog-output-headphones".to_string(),
            description: String::new(),
            port_type: None,
            output: true,
            available,
            profiles: vec![2],
            devices: vec![7],
        };
        card.enumerated(profile(2, "a2dp-sink-aac"));
        card.enumerated_port(port(true));
        assert!(card.finish_enumeration(2));
        card.enumerated(profile(2, "a2dp-sink-aac"));
        card.enumerated_port(port(false));
        assert!(card.finish_enumeration(2));
        assert!(!card.ports[&3].available);
    }
}
