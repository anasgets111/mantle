//! Card profile parsing, for ALSA and BlueZ devices alike, and BlueZ codec names.

use pipewire::spa::pod::{Object, Property, Value};
use pipewire::spa::sys as spa_sys;
use pipewire::spa::utils::Id;
use shared::state::audio::CardProfile;

/// Pulls a [`CardProfile`] from an `EnumProfile` or `Profile` object, e.g. BlueZ index 2,
/// `a2dp-sink-aac`, described as `"High Fidelity Playback (A2DP Sink, codec AAC)"`. `None` skips an
/// object missing its index or description; a missing availability counts as available.
pub(super) fn extract_profile(value: &Value) -> Option<CardProfile> {
    let Value::Object(object) = value else { return None };
    let mut index = None;
    let mut name = String::new();
    let mut description = None;
    let mut available = true;
    let (mut outputs, mut inputs) = (0u32, 0u32);
    for property in &object.properties {
        match (property.key, &property.value) {
            (spa_sys::SPA_PARAM_PROFILE_index, Value::Int(value)) => index = Some(*value),
            (spa_sys::SPA_PARAM_PROFILE_name, Value::String(value)) => name = value.clone(),
            (spa_sys::SPA_PARAM_PROFILE_description, Value::String(value)) => description = Some(value.clone()),
            (spa_sys::SPA_PARAM_PROFILE_available, Value::Id(Id(value))) => {
                available = *value != spa_sys::SPA_PARAM_AVAILABILITY_no;
            }
            // `[count, [class, nodes, "card.profile.devices", [device, ...]], ...]`, as `pw-dump` shows.
            (spa_sys::SPA_PARAM_PROFILE_classes, Value::Struct(classes)) => {
                for class in classes.iter().skip(1) {
                    let Value::Struct(class) = class else { continue };
                    let [Value::String(class), Value::Int(nodes), ..] = class.as_slice() else { continue };
                    let nodes = u32::try_from(*nodes).unwrap_or(0);
                    match class.as_str() {
                        "Audio/Sink" => outputs = outputs.saturating_add(nodes),
                        "Audio/Source" => inputs = inputs.saturating_add(nodes),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    let description = description?;
    let codec = codec_from_name(&name).or_else(|| codec_of(&description));
    Some(CardProfile { index: index?, name, description, codec, available, outputs, inputs })
}

/// The codec after a BlueZ profile name's role, e.g. `"AAC"` from `a2dp-sink-aac`, or `None` for
/// `off` or a bare `a2dp-sink`. Read before the description because the name is never translated.
fn codec_from_name(name: &str) -> Option<String> {
    let codec = ["a2dp-sink-", "a2dp-duplex-", "headset-head-unit-", "bap-sink-", "bap-duplex-"]
        .iter()
        .find_map(|role| name.strip_prefix(role))?;
    let spelled = match codec {
        "aptx" => "aptX".to_string(),
        "aptx_hd" => "aptX HD".to_string(),
        "aptx_ll" => "aptX LL".to_string(),
        "msbc" => "mSBC".to_string(),
        "faststream" => "FastStream".to_string(),
        other => other.replace('_', "-").to_uppercase(),
    };
    (!spelled.is_empty()).then_some(spelled)
}

/// The codec a BlueZ profile description names, e.g. `"AAC"` from
/// `"High Fidelity Playback (A2DP Sink, codec AAC)"`, or `None` for a profile without one, such as
/// `Off`. The fallback for a name [`codec_from_name`] cannot read; it matches only an English
/// description.
fn codec_of(description: &str) -> Option<String> {
    let rest = &description[description.find("codec ")? + "codec ".len()..];
    let codec = rest.split([')', ',']).next()?.trim();
    (!codec.is_empty()).then(|| codec.to_string())
}

/// Builds the `SPA_PARAM_Profile` object that switches a device to profile `index`. `save: true`
/// keeps the choice for the device's next connection, as the other mixer writes do.
pub(super) fn profile_object(index: i32) -> Value {
    Value::Object(Object {
        type_: spa_sys::SPA_TYPE_OBJECT_ParamProfile,
        id: spa_sys::SPA_PARAM_Profile,
        properties: vec![
            Property::new(spa_sys::SPA_PARAM_PROFILE_index, Value::Int(index)),
            Property::new(spa_sys::SPA_PARAM_PROFILE_save, Value::Bool(true)),
        ],
    })
}

/// The MAC in WirePlumber's BlueZ card name, `bluez_card.AA_BB_CC_DD_EE_FF` to
/// `AA:BB:CC:DD:EE:FF`. The card's global props never carry `api.bluez5.address`: `impl-device.c`
/// copies only its `global_keys` (`device.name` among them) onto a device global.
pub(super) fn mac_from_card_name(name: &str) -> Option<String> {
    let address = name.strip_prefix("bluez_card.")?;
    (address.len() == 17).then(|| address.replace('_', ":"))
}

#[cfg(test)]
mod tests {
    use super::super::master::serialize_pod;
    use super::*;

    #[test]
    fn a_profile_object_names_the_index_and_asks_to_be_saved() {
        // Round-tripped through bytes, because those bytes are what `set_param` hands to C.
        let bytes = serialize_pod(&profile_object(3)).expect("a Profile object must serialize");
        let (_, value) = pipewire::spa::pod::deserialize::PodDeserializer::deserialize_from::<Value>(&bytes)
            .expect("the bytes must read back as a pod");
        let Value::Object(object) = value else { panic!("a Profile must be an object") };
        assert_eq!(object.id, spa_sys::SPA_PARAM_Profile);
        let has = |key, expected: Value| object.properties.iter().any(|p| p.key == key && p.value == expected);
        assert!(has(spa_sys::SPA_PARAM_PROFILE_index, Value::Int(3)));
        assert!(has(spa_sys::SPA_PARAM_PROFILE_save, Value::Bool(true)));
    }

    fn enum_profile(index: i32, name: &str, description: &str, availability: u32) -> Value {
        Value::Object(Object {
            type_: spa_sys::SPA_TYPE_OBJECT_ParamProfile,
            id: spa_sys::SPA_PARAM_EnumProfile,
            properties: vec![
                Property::new(spa_sys::SPA_PARAM_PROFILE_index, Value::Int(index)),
                Property::new(spa_sys::SPA_PARAM_PROFILE_name, Value::String(name.to_string())),
                Property::new(spa_sys::SPA_PARAM_PROFILE_description, Value::String(description.to_string())),
                Property::new(spa_sys::SPA_PARAM_PROFILE_available, Value::Id(Id(availability))),
            ],
        })
    }

    #[test]
    fn extract_profile_reads_index_description_availability_and_codec() {
        let aac = "High Fidelity Playback (A2DP Sink, codec AAC)";
        assert_eq!(
            extract_profile(&enum_profile(2, "a2dp-sink-aac", aac, spa_sys::SPA_PARAM_AVAILABILITY_yes)),
            Some(CardProfile {
                index: 2,
                name: "a2dp-sink-aac".to_string(),
                description: aac.to_string(),
                codec: Some("AAC".to_string()),
                available: true,
                outputs: 0,
                inputs: 0,
            })
        );
        let gone = enum_profile(3, "a2dp-sink-aac", aac, spa_sys::SPA_PARAM_AVAILABILITY_no);
        assert_eq!(extract_profile(&gone).map(|profile| profile.available), Some(false));
        assert_eq!(extract_profile(&Value::Bool(true)), None);

        let codec = |name, description| {
            let value = enum_profile(0, name, description, spa_sys::SPA_PARAM_AVAILABILITY_yes);
            extract_profile(&value).and_then(|profile| profile.codec)
        };
        // A translated description names no codec in English; the name still does.
        assert_eq!(codec("a2dp-sink-aac", "High-Fidelity-Wiedergabe (A2DP-Senke, Codec AAC)").as_deref(), Some("AAC"));
        assert_eq!(codec("a2dp-sink", "High Fidelity Playback (A2DP Sink, codec SBC)").as_deref(), Some("SBC"));
        assert_eq!(codec("off", "Off"), None);
        assert_eq!(codec("output:analog-stereo", "Analog Stereo Output"), None);
    }

    /// Any PipeWire client chooses these counts.
    #[test]
    fn node_counts_too_large_to_add_up_are_capped() {
        let class = |name: &str| Value::Struct(vec![Value::String(name.to_string()), Value::Int(i32::MAX)]);
        let classes = [vec![Value::Int(6)], vec![class("Audio/Sink"); 3], vec![class("Audio/Source"); 3]].concat();
        let mut value = enum_profile(1, "huge", "Huge", spa_sys::SPA_PARAM_AVAILABILITY_yes);
        let Value::Object(object) = &mut value else { unreachable!() };
        object.properties.push(Property::new(spa_sys::SPA_PARAM_PROFILE_classes, Value::Struct(classes)));
        let profile = extract_profile(&value).unwrap();
        assert_eq!((profile.outputs, profile.inputs), (u32::MAX, u32::MAX));
    }
}
