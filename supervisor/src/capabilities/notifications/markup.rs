//! Allowlist parser for `<b>`, `<i>`, `<u>`, `<a href>`, and `<img src>` body markup.

use std::sync::LazyLock;

use regex_lite::Regex;

use super::NotificationSpan;

/// Matches HTML-ish opening, closing, or self-closing tags with quoted attributes.
/// ADR-0033's grammar stays linear-time and non-backtracking.
static TAG_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"</?[a-zA-Z][a-zA-Z0-9]*(?:\s+[a-zA-Z_:][a-zA-Z0-9_:-]*\s*=\s*(?:"[^"]*"|'[^']*'))*\s*/?>"#)
        .expect("TAG_PATTERN is a valid, hand-checked regex literal")
});

/// A [`TAG_PATTERN`] tag that the end of the input leaves unfinished.
static UNFINISHED_TAG_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"</?(?:[a-zA-Z][a-zA-Z0-9]*(?:\s+[a-zA-Z_:][a-zA-Z0-9_:-]*\s*=\s*(?:"[^"]*"|'[^']*'))*(?:\s*/?|\s+[a-zA-Z_:][a-zA-Z0-9_:-]*\s*(?:=\s*(?:"[^"]*|'[^']*)?)?))?$"#,
    )
    .expect("UNFINISHED_TAG_PATTERN is a valid, hand-checked regex literal")
});

/// Extracts `key="value"` and `key='value'` attributes.
static ATTR_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"([a-zA-Z_:][a-zA-Z0-9_:-]*)\s*=\s*(?:"([^"]*)"|'([^']*)')"#)
        .expect("ATTR_PATTERN is a valid, hand-checked regex literal")
});

/// [`classify_tag`]'s recognized or rejected tag forms.
#[derive(Debug, Clone, PartialEq)]
enum ClassifiedTag {
    OpenBold,
    CloseBold,
    OpenItalic,
    CloseItalic,
    OpenUnderline,
    CloseUnderline,
    /// `<a href="URL">`; no `href` is [`ClassifiedTag::Ignored`].
    OpenAnchor(String),
    CloseAnchor,
    /// `<img src="PATH">`, self-closing or not; `alt` is discarded. No `src` is ignored.
    Image(String),
    /// `<script>`/`<style>` opening an opaque block discarded through its matching close tag.
    OpaqueOpen(String),
    /// Unrecognized/malformed tags or missing required attributes. Strip only the tag; unlike
    /// `OpaqueOpen`, preserve surrounding text. Script/style content is dropped.
    Ignored,
}

fn extract_attr(attrs: &str, key: &str) -> Option<String> {
    let caps = ATTR_PATTERN.captures_iter(attrs).find(|caps| caps[1].eq_ignore_ascii_case(key))?;
    caps.get(2).or(caps.get(3)).map(|value| decode_entities(value.as_str()))
}

/// Where an entity's `;` may sit, counted from its `&`; past it the `&` is text.
const MAX_ENTITY_END: usize = 10;

/// Decodes the XML entities a `body-markup` client escapes with; an unknown one stays literal.
fn decode_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let decoded = rest.find(';').filter(|&end| end <= MAX_ENTITY_END).and_then(|end| {
            let ch = match &rest[1..end] {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                reference => {
                    let code = match reference.strip_prefix("#x").or_else(|| reference.strip_prefix("#X")) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok(),
                        None => reference.strip_prefix('#').and_then(|decimal| decimal.parse().ok()),
                    };
                    char::from_u32(code?)?
                }
            };
            Some((ch, end + 1))
        });
        let (ch, len) = decoded.unwrap_or(('&', 1));
        out.push(ch);
        rest = &rest[len..];
    }
    out.push_str(rest);
    out
}

/// `raw` cut to `max_bytes` at a character boundary, without the tag or entity the cut runs through.
/// The bytes past the cut say whether it was one: a stray `<` or an unclosed quote stays as text. A
/// tag that needs more than `max_bytes` of them counts as unclosed, except an `<img>`, whose `src` may
/// be a whole inline image.
pub(super) fn truncate_markup(raw: &str, max_bytes: usize) -> &str {
    let mut cut = &raw[..raw.floor_char_boundary(max_bytes)];
    if cut.len() == raw.len() {
        return raw;
    }
    let ahead = &raw[..raw.floor_char_boundary(2 * max_bytes)];
    if let Some(tag) = UNFINISHED_TAG_PATTERN.find(cut) {
        let rest = &ahead[tag.start()..];
        let starts = |pattern: &Regex| pattern.find(rest).is_some_and(|found| found.start() == 0);
        let long_image = ahead.len() < raw.len()
            && rest.get(..4).is_some_and(|name| name.eq_ignore_ascii_case("<img"))
            && rest[4..].starts_with(char::is_whitespace)
            && starts(&UNFINISHED_TAG_PATTERN);
        if starts(&TAG_PATTERN) || long_image {
            cut = &cut[..tag.start()];
        }
    }
    if let Some(at) = cut.rfind('&')
        && let Some(len) = raw.as_bytes()[at..].iter().take(MAX_ENTITY_END + 1).position(|&byte| byte == b';')
        && at + len >= cut.len()
        && decode_entities(&raw[at..=at + len]) != raw[at..=at + len]
    {
        cut = &cut[..at];
    }
    cut
}

/// Classifies a `TAG_PATTERN` match; malformed input falls to [`ClassifiedTag::Ignored`].
fn classify_tag(raw: &str) -> ClassifiedTag {
    let inner = &raw[1..raw.len() - 1];
    let is_closing = inner.starts_with('/');
    let body = if is_closing { &inner[1..] } else { inner };
    let body = body.trim_end_matches('/').trim();

    let name_end = body.find(char::is_whitespace).unwrap_or(body.len());
    let name = body[..name_end].to_ascii_lowercase();
    let attrs = &body[name_end..];

    if is_closing {
        return match name.as_str() {
            "b" => ClassifiedTag::CloseBold,
            "i" => ClassifiedTag::CloseItalic,
            "u" => ClassifiedTag::CloseUnderline,
            "a" => ClassifiedTag::CloseAnchor,
            _ => ClassifiedTag::Ignored,
        };
    }

    match name.as_str() {
        "b" => ClassifiedTag::OpenBold,
        "i" => ClassifiedTag::OpenItalic,
        "u" => ClassifiedTag::OpenUnderline,
        "a" => extract_attr(attrs, "href").map(ClassifiedTag::OpenAnchor).unwrap_or(ClassifiedTag::Ignored),
        "img" => extract_attr(attrs, "src").map(ClassifiedTag::Image).unwrap_or(ClassifiedTag::Ignored),
        "script" | "style" => ClassifiedTag::OpaqueOpen(name),
        _ => ClassifiedTag::Ignored,
    }
}

fn is_closing_tag_named(raw: &str, opaque_name: &str) -> bool {
    let inner = raw.trim_start_matches('<').trim_end_matches('>');
    inner.strip_prefix('/').is_some_and(|name| name.trim().eq_ignore_ascii_case(opaque_name))
}

/// Flushes non-empty `current` into a styled [`NotificationSpan::Text`].
fn flush_text(
    spans: &mut Vec<NotificationSpan>,
    current: &mut String,
    bold: u32,
    italic: u32,
    underline: u32,
    href: Option<String>,
) {
    if current.is_empty() {
        return;
    }
    spans.push(NotificationSpan::Text {
        text: decode_entities(&std::mem::take(current)),
        bold: bold > 0,
        italic: italic > 0,
        underline: underline > 0,
        href,
    });
}

/// Parses exactly the five allowlisted constructs (ADR-0033). `<img>` paths stay unvalidated;
/// [`super::icon::sanitize_body`] applies [`super::icon::validate_trusted_path`] separately so this remains filesystem-free.
///
/// Style depth counters compose nesting (`<b><i>x</i></b>` is both styles), and unclosed tags
/// style through end-of-input, matching mako. `href` uses a stack; the innermost target wins.
pub(super) fn parse_markup(input: &str) -> Vec<NotificationSpan> {
    let mut spans = Vec::new();
    let mut current = String::new();
    let mut bold = 0u32;
    let mut italic = 0u32;
    let mut underline = 0u32;
    let mut href_stack: Vec<String> = Vec::new();
    let mut opaque: Option<String> = None;
    let mut last_end = 0;

    for m in TAG_PATTERN.find_iter(input) {
        let literal = &input[last_end..m.start()];
        last_end = m.end();

        if let Some(opaque_name) = &opaque {
            if is_closing_tag_named(m.as_str(), opaque_name) {
                opaque = None;
            }
            continue;
        }

        current.push_str(literal);
        // A tag that changes a depth ends the text before it, in the old style; a stray close tag
        // changes none, so it never splits a span.
        let depths = (bold, italic, underline, href_stack.len());
        let href = href_stack.last().cloned();
        let mut image = None;
        match classify_tag(m.as_str()) {
            ClassifiedTag::OpenBold => bold += 1,
            ClassifiedTag::CloseBold => bold = bold.saturating_sub(1),
            ClassifiedTag::OpenItalic => italic += 1,
            ClassifiedTag::CloseItalic => italic = italic.saturating_sub(1),
            ClassifiedTag::OpenUnderline => underline += 1,
            ClassifiedTag::CloseUnderline => underline = underline.saturating_sub(1),
            ClassifiedTag::OpenAnchor(target) => href_stack.push(target),
            ClassifiedTag::CloseAnchor => {
                href_stack.pop();
            }
            ClassifiedTag::Image(src) => image = Some(NotificationSpan::Image { image_path: src }),
            ClassifiedTag::OpaqueOpen(name) => opaque = Some(name),
            ClassifiedTag::Ignored => {}
        }
        if image.is_some() || depths != (bold, italic, underline, href_stack.len()) {
            flush_text(&mut spans, &mut current, depths.0, depths.1, depths.2, href);
        }
        spans.extend(image);
    }

    if opaque.is_none() {
        current.push_str(&input[last_end..]);
    }
    flush_text(&mut spans, &mut current, bold, italic, underline, href_stack.last().cloned());
    spans
}

#[cfg(test)]
mod tests {
    use super::super::test_support::text;
    use super::*;

    #[test]
    fn parse_markup_yields_one_styled_span_for_plain_text_allowed_tags_and_literal_entities() {
        // (label, input, text, bold, italic, underline)
        let cases = [
            ("plain text is a single unstyled span", "hello world", "hello world", false, false, false),
            ("bold", "<b>bold</b>", "bold", true, false, false),
            ("italic", "<i>italic</i>", "italic", false, true, false),
            ("underline", "<u>underline</u>", "underline", false, false, true),
            ("allowed tags nest", "<b><i>text</i></b>", "text", true, true, false),
            ("an unclosed tag styles to the end of input", "<b>bold text", "bold text", true, false, false),
            (
                "an unknown or malformed entity stays literal",
                "&nbsp; AT&T &#xZZ; &",
                "&nbsp; AT&T &#xZZ; &",
                false,
                false,
                false,
            ),
        ];
        for (label, input, expected, bold, italic, underline) in cases {
            assert_eq!(parse_markup(input), vec![text(expected, bold, italic, underline, None)], "{label}");
        }
        assert_eq!(parse_markup(""), Vec::new());
    }

    #[test]
    fn parse_markup_strips_disallowed_markup_but_keeps_the_surrounding_text() {
        for (input, expected) in [
            ("before<style>.x{color:red}</style>after", "beforeafter"),
            ("before<script><b>x</b></script>after", "beforeafter"),
            (r#"before<img alt="no src">after"#, "beforeafter"),
            ("before<a>no href</a>after", "beforeno hrefafter"),
            ("before<div>middle</div>after", "beforemiddleafter"),
        ] {
            assert_eq!(parse_markup(input), vec![text(expected, false, false, false, None)], "{input}");
        }
    }

    #[test]
    fn a_cut_drops_only_the_tag_or_entity_it_runs_through() {
        // (raw, bytes kept by the cut, result)
        for (raw, max, expected) in [
            (r#"hi <a href="https://x/?a>b">link</a>"#, 26, "hi "),
            (r#"hi <img src="data:image/png;base64,iVBORw0KGgo="/> there"#, 16, "hi "),
            ("hi <a href='https://x/?a>b'>link</a>", 26, "hi "),
            ("hi <IMG\n src=\"data:image/png;base64,iVBORw0KGgo=\"/> there", 18, "hi "),
            (r#"hi <img alt="a" src = "/x.png"/>"#, 20, "hi "),
            ("hi <b>bold</b>", 12, "hi <b>bold"),
            ("hi <b>bold</b>", 4, "hi "),
            ("hi <b>bold</b>", 6, "hi <b>"),
            ("a &amp; b", 5, "a "),
            ("a &amp; b", 6, "a "),
            ("a &amp; b", 7, "a &amp;"),
            ("a &#x263A; b", 8, "a "),
            ("a &#x000263A; b", 8, "a "),
            ("AT&T now; then", 6, "AT&T n"),
            ("1 <b then text, more", 14, "1 <b then text"),
            ("1 < 2, more", 3, "1 <"),
            (r#"<a href="x>link</a> more"#, 20, r#"<a href="x>link</a> "#),
            (r#"<img src="x> and more, unclosed"#, 20, r#"<img src="x> and mor"#),
            ("日本語", 7, "日本"),
            // Not cut, so a stray `<`, tag or `&` stays.
            ("a & b <", 7, "a & b <"),
            (r#"x &am <a href="y"#, 99, r#"x &am <a href="y"#),
        ] {
            assert_eq!(truncate_markup(raw, max), expected, "{raw} at {max}");
        }
    }

    #[test]
    fn parse_markup_decodes_entities_in_text_and_attributes() {
        let spans =
            parse_markup(r#"&quot;a&amp;b&quot; &lt;i&gt; &#39;&#x263A; <a href="https://x/?a=1&amp;b=2">l</a>"#);
        assert_eq!(
            spans,
            vec![
                text("\"a&b\" <i> '☺ ", false, false, false, None),
                text("l", false, false, false, Some("https://x/?a=1&b=2"))
            ]
        );
        assert_eq!(
            parse_markup(r#"<a title="it's" href='https://x/?q="a"'>l</a>"#),
            vec![text("l", false, false, false, Some(r#"https://x/?q="a""#))],
            "single quotes too"
        );
    }
}
