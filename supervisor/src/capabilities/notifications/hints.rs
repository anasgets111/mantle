//! Custom serde deserialization and hint extraction helpers for `a{sv}` `Notify` hints (ADR-0033).

use serde::Deserialize;
use serde::de::MapAccess;
use zbus::zvariant::Type;

use shared::state::notifications::Urgency;

use crate::capabilities::{Dict, DictFields, Hint, truncate_utf8_bytes};

use super::icon::RawImageData;
use super::{MAX_DESKTOP_ENTRY_BYTES, MAX_REPLY_PLACEHOLDER_BYTES};

/// Maps raw urgency byte 0/1/2; absent or malformed hints default to `Normal` (ADR-0033).
pub(super) fn urgency_from_hint_byte(byte: Option<u8>) -> Urgency {
    match byte {
        Some(0) => Urgency::Low,
        Some(2) => Urgency::Critical,
        _ => Urgency::Normal,
    }
}

/// Carries `desktop-entry` (ADR-0101), or `None` when absent, empty, or containing `/`. Desktop
/// ids use dashes for subdirectories, so a slash is not an id and cannot reach `by_app_id`.
pub(super) fn desktop_entry_from_hint(value: Option<&str>) -> Option<String> {
    let value = value.filter(|value| !value.is_empty() && !value.contains('/'))?;
    Some(truncate_utf8_bytes(value, MAX_DESKTOP_ENTRY_BYTES))
}

/// Carries the capped reply placeholder (ADR-0101), or `None` when absent/empty.
pub(super) fn reply_placeholder_from_hint(value: Option<&str>) -> Option<String> {
    let value = value.filter(|value| !value.is_empty())?;
    Some(truncate_utf8_bytes(value, MAX_REPLY_PLACEHOLDER_BYTES))
}

/// `Notify`'s `a{sv}`, decoded to the hints this server reads.
///
/// A `zvariant::Value` holds an array as one `Value` per element, so an `ay` that reaches one
/// costs 72 bytes for every pixel byte at a length the sender picks. Keys named here decode
/// straight to their Rust type instead; keys not named here are skipped without allocating.
#[derive(Default, Type)]
#[zvariant(signature = "a{sv}")]
pub(super) struct Hints {
    pub(super) urgency: Option<u8>,
    pub(super) action_icons: Option<bool>,
    pub(super) resident: Option<bool>,
    pub(super) transient: Option<bool>,
    pub(super) desktop_entry: Option<String>,
    pub(super) reply_placeholder: Option<String>,
    pub(super) suppress_sound: Option<bool>,
    pub(super) sound_file: Option<String>,
    pub(super) sound_name: Option<String>,
    // The picture hints carry all three spellings the spec accumulated; `resolve_image_input`
    // ranks them.
    pub(super) image_data: Option<RawImageData>,
    pub(super) image_data_deprecated: Option<RawImageData>,
    pub(super) icon_data: Option<RawImageData>,
    pub(super) image_path: Option<String>,
    pub(super) image_path_deprecated: Option<String>,
}

/// Read as [`Dict`] rather than derived: serde's derive refuses a repeated key outright, and
/// refusing is the one outcome a notification server cannot afford, since the sender sees a D-Bus
/// error it ignores and the user simply never gets the notification.
impl<'de> Deserialize<'de> for Hints {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Dict::deserialize(deserializer).map(|Dict(hints)| hints)
    }
}

impl DictFields for Hints {
    fn read<'de, A: MapAccess<'de>>(&mut self, key: &str, map: &mut A) -> Result<bool, A::Error> {
        match key {
            "urgency" => self.urgency = map.next_value_seed(Hint::new())?,
            "action-icons" => self.action_icons = map.next_value_seed(Hint::new())?,
            "resident" => self.resident = map.next_value_seed(Hint::new())?,
            "transient" => self.transient = map.next_value_seed(Hint::new())?,
            "desktop-entry" => self.desktop_entry = map.next_value_seed(Hint::new())?,
            "x-kde-reply-placeholder-text" => self.reply_placeholder = map.next_value_seed(Hint::new())?,
            "suppress-sound" => self.suppress_sound = map.next_value_seed(Hint::new())?,
            "sound-file" => self.sound_file = map.next_value_seed(Hint::new())?,
            "sound-name" => self.sound_name = map.next_value_seed(Hint::new())?,
            "image-data" => self.image_data = map.next_value_seed(Hint::new())?,
            "image_data" => self.image_data_deprecated = map.next_value_seed(Hint::new())?,
            "icon_data" => self.icon_data = map.next_value_seed(Hint::new())?,
            "image-path" => self.image_path = map.next_value_seed(Hint::new())?,
            "image_path" => self.image_path_deprecated = map.next_value_seed(Hint::new())?,
            _ => return Ok(false),
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use zbus::zvariant::serialized::Context;
    use zbus::zvariant::{Array, LE, Signature, StructureBuilder, Value, to_bytes};

    use super::super::icon;
    use super::*;

    /// A valid 1x1 RGBA `(iiibiiay)` image-data hint.
    fn one_pixel_image_data() -> zbus::zvariant::Value<'static> {
        let mut pixels = Array::new(&Signature::U8);
        for byte in [0x11u8, 0x22, 0x33, 0x44] {
            pixels.append(Value::U8(byte)).expect("a u8 matches this array's declared signature");
        }
        Value::Structure(
            StructureBuilder::new()
                .add_field(1i32)
                .add_field(1i32)
                .add_field(4i32)
                .add_field(true)
                .add_field(8i32)
                .add_field(4i32)
                .append_field(Value::Array(pixels))
                .build()
                .expect("a 7-field (iiibiiay) structure is well-formed"),
        )
    }

    /// One hint with an off-spec signature must cost that hint and nothing else: a sender who
    /// types `transient` wrong still gets its notification shown, as it did when every value was
    /// a `Value` and a bad match simply returned `None`.
    #[test]
    fn every_hint_lands_in_its_own_field() {
        let hints: HashMap<&str, Value<'_>> = HashMap::from([
            ("urgency", Value::U8(2)),
            ("action-icons", Value::from(true)),
            ("resident", Value::from(true)),
            ("transient", Value::from(true)),
            ("desktop-entry", Value::from("app")),
            ("x-kde-reply-placeholder-text", Value::from("reply")),
            ("suppress-sound", Value::from(true)),
            ("sound-file", Value::from("/s.oga")),
            ("sound-name", Value::from("bell")),
            ("image-data", one_pixel_image_data()),
            ("image_data", one_pixel_image_data()),
            ("icon_data", one_pixel_image_data()),
            ("image-path", Value::from("/a.png")),
            ("image_path", Value::from("/b.png")),
        ]);
        let encoded = to_bytes(Context::new_dbus(LE, 0), &hints).expect("a{sv} encodes");
        let (h, _): (Hints, _) = encoded.deserialize().expect("every hint decodes");
        let flags = (h.urgency, h.action_icons, h.resident, h.transient, h.suppress_sound);
        assert_eq!(flags, (Some(2), Some(true), Some(true), Some(true), Some(true)));
        let text = [
            &h.desktop_entry,
            &h.reply_placeholder,
            &h.sound_file,
            &h.sound_name,
            &h.image_path,
            &h.image_path_deprecated,
        ];
        assert_eq!(
            text.map(|text| text.as_deref()),
            [Some("app"), Some("reply"), Some("/s.oga"), Some("bell"), Some("/a.png"), Some("/b.png")]
        );
        assert!(h.image_data.is_some() && h.image_data_deprecated.is_some() && h.icon_data.is_some());
    }

    #[test]
    fn a_hint_typed_against_the_spec_drops_alone_and_the_rest_of_the_dict_still_decodes() {
        let mut oversized = Array::new(&Signature::U8);
        for byte in 0..64u8 {
            oversized.append(Value::U8(byte)).expect("a u8 matches this array's declared signature");
        }

        let hints: HashMap<String, Value<'_>> = HashMap::from([
            ("urgency".to_string(), Value::U8(2)),
            // `transient` is `b`; this sender says `u`.
            ("transient".to_string(), Value::U32(1)),
            ("desktop-entry".to_string(), Value::from("org.telegram.desktop")),
            ("image-data".to_string(), one_pixel_image_data()),
            // Never read, and never decoded: the bulk shape under an unnamed key.
            ("x-vendor-thumbnail".to_string(), Value::Array(oversized)),
        ]);

        let encoded = to_bytes(Context::new_dbus(LE, 0), &hints).expect("a{sv} encodes");
        let (decoded, _): (Hints, _) = encoded.deserialize().expect("a malformed hint must not fail the whole dict");

        assert_eq!(decoded.urgency, Some(2), "a well-typed hint beside a malformed one still decodes");
        assert_eq!(decoded.transient, None, "`u` where the spec says `b` drops that hint, not the notification");
        assert_eq!(decoded.desktop_entry.as_deref(), Some("org.telegram.desktop"));
        assert!(decoded.image_data.is_some_and(|image| icon::image_data_is_valid(&image)), "(iiibiiay) decodes");
    }
}
