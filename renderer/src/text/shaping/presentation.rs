//! Which characters ask to be drawn in colour or as plain text, and which faces can.

use std::ops::Range;

use parley_data::Properties;
use skrifa::FontRef;
use unicode_segmentation::UnicodeSegmentation;

use super::FontFace;

/// How a cluster asks to be drawn (UTS #51).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Presentation {
    /// U+FE0E.
    Text,
    /// U+FE0F, or an emoji sequence: a keycap, a flag, a skin tone, a ZWJ sequence.
    Colour,
    /// `Emoji_Presentation`, as ⚡ and 😀 have and ❤, © and digits do not.
    ColourByDefault,
}

/// The clusters of `text` that ask for a presentation. Any other takes the chain's order.
pub(super) fn presentations(text: &str) -> Vec<(Range<usize>, Presentation)> {
    // U+20E3, the keycap, is the lowest character that asks for one: Latin and Arabic stop here.
    if !text.chars().any(|ch| ch >= '\u{20E3}') {
        return Vec::new();
    }
    let asks = |cluster: &str| {
        let first = Properties::get(cluster.chars().next()?);
        if !first.is_emoji() {
            return None;
        }
        // A digit, `#` or `*` joins only into a keycap.
        let digit = cluster.starts_with(|ch: char| ch.is_ascii());
        let joins = |ch| match ch {
            '\u{20E3}' => true,
            '\u{200D}' | '\u{1F1E6}'..='\u{1F1FF}' => !digit,
            _ => !digit && Properties::get(ch).is_emoji_modifier(),
        };
        match () {
            () if cluster.contains('\u{FE0E}') => Some(Presentation::Text),
            () if cluster.contains('\u{FE0F}') || cluster.chars().skip(1).any(joins) => Some(Presentation::Colour),
            () => first.is_emoji_presentation().then_some(Presentation::ColourByDefault),
        }
    };
    // Parley panics past 65,535 styles and each of these adds one; the rest take the chain's order.
    text.grapheme_indices(true).filter_map(|(at, g)| Some((at..at + g.len(), asks(g)?))).take(10_000).collect()
}

/// Whether `face` holds colour glyphs, by the table pairs Blink's `ColorTableLookup` accepts.
pub(super) fn has_colour(face: &FontFace) -> bool {
    FontRef::from_index(face.data.as_ref(), face.index).is_ok_and(|font| {
        let has = |tag| font.table_data(skrifa::Tag::new(tag)).is_some();
        has(b"sbix") || has(b"COLR") && has(b"CPAL") || has(b"CBDT") && has(b"CBLC")
    })
}

#[cfg(test)]
mod tests {
    use super::super::FontData;
    use super::*;

    #[test]
    fn a_digit_or_hash_asks_for_colour_only_with_a_marker_or_as_a_keycap() {
        for text in ["1", "#", "*", "1\u{200D}", "#\u{200D}", "1\u{1F3FD}", "12:45 ▶", "©"] {
            let asked = presentations(text);
            assert!(!asked.iter().any(|(at, _)| at.start == 0), "{text:?} asked for {asked:?}");
        }
        assert_eq!(presentations("1\u{20E3}"), [(0..4, Presentation::Colour)]);
    }

    #[test]
    fn a_skin_tone_a_joiner_or_a_flag_asks_for_colour_and_another_mark_does_not() {
        assert_eq!(presentations("☝\u{1F3FD}"), [(0..7, Presentation::Colour)]);
        assert_eq!(presentations("❤\u{200D}🔥"), [(0..10, Presentation::Colour)]);
        assert_eq!(presentations("🇪🇬"), [(0..8, Presentation::Colour)]);
        assert_eq!(presentations("❤\u{301}"), []);
    }

    #[test]
    fn colour_glyphs_need_sbix_or_both_tables_of_a_pair() {
        let coloured = |tags: &[&[u8; 4]]| {
            let mut font = vec![0, 1, 0, 0, 0, tags.len() as u8, 0, 0, 0, 0, 0, 0];
            for tag in tags {
                font.extend_from_slice(*tag);
                // Checksum, offset (0 would read as no table) and length.
                font.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 12, 0, 0, 0, 0]);
            }
            has_colour(&FontFace { data: FontData(std::sync::Arc::new(font)), index: 0, id: fontdb::ID::dummy() })
        };
        for tags in [&[b"sbix"][..], &[b"COLR", b"CPAL"], &[b"CBDT", b"CBLC"]] {
            assert!(coloured(tags), "{tags:?}");
        }
        for tag in [b"COLR", b"CPAL", b"CBDT", b"CBLC", b"glyf"] {
            assert!(!coloured(&[tag]), "{tag:?}");
        }
    }
}
