//! Path-trust validator for `<img src>`, `image-path`, action-icon paths, and registered sound
//! files; validates, encodes and spools the decoded image-data hints, and safely deletes spooled
//! icons. [`super::hints`] is what decodes them off the wire.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use zbus::zvariant::Type;

use crate::capabilities::shm_icons;

use super::markup::{parse_markup, truncate_markup};
use super::{
    MAX_APP_ICON_NAME_BYTES, MAX_BODY_BYTES, MAX_BODY_JSON_BYTES, MAX_IMAGE_DIMENSION, MAX_PATH_BYTES, NotificationSpan,
};
use crate::capabilities::file_url::file_url_to_path;
use crate::capabilities::truncate_utf8_bytes;

/// ADR-0033's trusted icon roots, with `$XDG_DATA_HOME` and `$HOME` resolved at runtime. Tests
/// inject fixture roots.
pub(super) fn default_trusted_icon_roots() -> Vec<PathBuf> {
    let mut roots = vec![PathBuf::from("/usr/share/icons"), PathBuf::from("/usr/share/pixmaps")];
    roots.extend(shared::xdg_dir("XDG_DATA_HOME", ".local/share").map(|dir| dir.join("icons")));
    roots.extend(std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".icons")));
    roots
}

/// Accepts only an existing regular file under a trusted absolute root (ADR-0033). Canonicalizing
/// both sides rejects `..` traversal and symlinks escaping the root. Relative paths and bare theme
/// names degrade to no icon.
pub(super) fn validate_trusted_path(path: impl AsRef<Path>, trusted_roots: &[PathBuf]) -> Option<PathBuf> {
    let candidate = path.as_ref();
    if !candidate.is_absolute() {
        return None;
    }
    let canonical = candidate.canonicalize().ok()?;
    // Every caller renders the path as a string; refuse one that would be lossy-converted.
    if canonical.to_str()?.len() > MAX_PATH_BYTES || !canonical.is_file() {
        return None;
    }
    trusted_roots.iter().any(|root| shm_icons::is_within(&canonical, root)).then_some(canonical)
}

/// `image-path`/`app_icon` hint as a path: a `file://` URI is decoded, anything else is kept as is.
pub(super) fn hint_path(hint: &str) -> PathBuf {
    file_url_to_path(hint).unwrap_or_else(|| PathBuf::from(hint))
}

/// Truncates and parses `Notify` body markup, then validates every `<img src>` path. Untrusted
/// images are dropped (ADR-0033 closes arbitrary local-file disclosure through body markup); a
/// `file://` URI is decoded first, as for `image-path`. A body past [`MAX_BODY_JSON_BYTES`] ends
/// there, at a character boundary; counted here because a validated path can outgrow its `src`.
pub(super) fn sanitize_body(raw_body: &str, trusted_roots: &[PathBuf]) -> Vec<NotificationSpan> {
    let spans = parse_markup(truncate_markup(raw_body, MAX_BODY_BYTES)).into_iter().filter_map(|span| match span {
        NotificationSpan::Image { image_path } => validate_trusted_path(hint_path(&image_path), trusted_roots)
            .map(|validated| NotificationSpan::Image { image_path: validated.to_string_lossy().into_owned() }),
        text_span => Some(text_span),
    });
    let mut body = Vec::new();
    let mut left = MAX_BODY_JSON_BYTES;
    for mut span in spans {
        // Plus the comma between spans.
        let cost = json_len(&span) + 1;
        if cost <= left {
            left -= cost;
            body.push(span);
            continue;
        }
        if let NotificationSpan::Text { text, .. } = &mut span {
            let mut over = cost - left;
            while over > 0
                && let Some(last) = text.pop()
            {
                over = over.saturating_sub(json_len(&last) - 2);
            }
            if !text.is_empty() {
                body.push(span);
            }
        }
        break;
    }
    body
}

/// Bytes `value` takes as JSON, a character's two quotes included.
fn json_len(value: &impl serde::Serialize) -> usize {
    serde_json::to_vec(value).expect("spans and characters always serialize").len()
}

// Freedesktop `image-data`/`icon_data` is `(iiibiiay)`, unlike tray's square-only ARGB32
// `IconPixmap`. Deriving the decode keeps `data` one byte per byte; see `Hints`.

#[derive(Debug, Clone, PartialEq, Deserialize, Type)]
pub(super) struct RawImageData {
    width: i32,
    height: i32,
    rowstride: i32,
    has_alpha: bool,
    bits_per_sample: i32,
    channels: i32,
    data: Vec<u8>,
}

/// Validates image-data bounds and the "ARGB icon rejection": positive dimensions up to
/// [`MAX_IMAGE_DIMENSION`], 8-bit samples only, channels matching alpha (3=RGB, 4=RGBA), and rows
/// `rowstride` apart, the last one with or without its padding, as GdkPixbuf sends it.
/// ponytail: no 16-bit/float support until a real sender needs it.
pub(super) fn image_data_is_valid(image: &RawImageData) -> bool {
    // Widened: computed before the checks below bound either factor.
    let row = i64::from(image.width) * i64::from(image.channels);
    image.width > 0
        && image.height > 0
        && image.width <= MAX_IMAGE_DIMENSION
        && image.height <= MAX_IMAGE_DIMENSION
        && image.bits_per_sample == 8
        && image.channels == if image.has_alpha { 4 } else { 3 }
        && i64::from(image.rowstride) >= row
        && (image.rowstride as usize * (image.height as usize - 1) + row as usize
            ..=image.rowstride as usize * image.height as usize)
            .contains(&image.data.len())
}

/// Encodes checked [`RawImageData`] to PNG. Unlike `tray`'s `encode_argb32_to_png`, no
/// channel reorder is needed: freedesktop data is RGB(A) row-major, not ARGB network-byte-order
/// pixmaps.
pub(super) fn encode_image_data_to_png(image: &RawImageData) -> Result<Vec<u8>, png::EncodingError> {
    let color = if image.has_alpha { png::ColorType::Rgba } else { png::ColorType::Rgb };
    let row = (image.width * image.channels) as usize;
    let rows: Vec<u8> = image.data.chunks(image.rowstride as usize).flat_map(|line| &line[..row]).copied().collect();
    shm_icons::encode_png(image.width as u32, image.height as u32, color, &rows)
}

pub(super) fn write_icon_png(id: u32, png_bytes: &[u8]) -> std::io::Result<String> {
    shm_icons::write_png("notifications", &format!("notif-{id}.png"), png_bytes)
}

/// `Notification.image_path` may be our spooled copy or a client's own `image-path`/`app_icon`
/// (for example under `/usr/share/icons`); only the first is ours to delete.
pub(super) fn delete_icon_file(path: &str) {
    shm_icons::remove_png("notifications", path);
}

/// Splits `image-path`/`image_path` into `(picture, theme name)` (ADR-0096).
///
/// A `file://` URI or a freedesktop theme name is allowed; `file://` is the only URI schema
/// supported right now. Paths use [`validate_trusted_path`]; names have no path to validate.
/// Leaving names in the picture chain caused ADR-0091's `app_icon` bug, so they move to the
/// application-icon path.
///
/// Split on `/`: using `is_absolute` would misclassify `"../../etc/passwd"` as a theme name and
/// pass it to renderer lookup.
pub(super) fn split_image_path_hint(hint: Option<String>) -> (Option<String>, Option<String>) {
    match hint.filter(|hint| !hint.is_empty()) {
        Some(hint) if !hint_path(&hint).to_string_lossy().contains('/') => (None, Some(hint)),
        hint => (hint, None),
    }
}

/// Resolves `Notify`'s positional `app_icon` into something a config can draw (ADR-0091).
///
/// Theme names (`"firefox"`, `"org.telegram.desktop"`) pass through for renderer resolution
/// (`icon { name = ... }`, ADR-0054 decision 2); absolute paths and `file://` URIs use the trusted
/// root check.
///
/// A separator check, not `is_absolute`, keeps `../../etc/passwd` from becoming a theme name.
pub(super) fn resolve_app_icon(app_icon: Option<String>, trusted_roots: &[PathBuf]) -> Option<String> {
    let app_icon = app_icon.filter(|icon| !icon.is_empty())?;
    let path = hint_path(&app_icon);
    let stripped = path.to_string_lossy();
    if !stripped.contains('/') {
        return Some(truncate_utf8_bytes(&stripped, MAX_APP_ICON_NAME_BYTES));
    }
    validate_trusted_path(path, trusted_roots).map(|path| path.to_string_lossy().into_owned())
}

#[cfg(test)]
pub(super) fn valid_rgba_image(width: i32, height: i32) -> RawImageData {
    let channels = 4;
    let rowstride = width * channels;
    RawImageData {
        width,
        height,
        rowstride,
        has_alpha: true,
        bits_per_sample: 8,
        channels,
        data: vec![0u8; (rowstride * height) as usize],
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::text;
    use super::*;

    #[test]
    fn validate_trusted_path_rejects_an_outside_path_a_traversal_and_a_symlink_escape() {
        let trusted_dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let roots = [trusted_dir.path().to_path_buf()];
        let outside_file = outside_dir.path().join("icon.png");
        std::fs::write(&outside_file, b"x").unwrap();
        assert_eq!(validate_trusted_path(outside_file.to_str().unwrap(), &roots), None, "outside every root");

        // Build traversal through the trusted dir's parent instead of assuming temp-dir layout.
        let escape_path = trusted_dir.path().join("..").join(outside_dir.path().file_name().unwrap()).join("icon.png");
        assert_eq!(validate_trusted_path(escape_path.to_str().unwrap(), &roots), None, "directory traversal");

        let symlink_path = trusted_dir.path().join("escape.png");
        std::os::unix::fs::symlink(&outside_file, &symlink_path).unwrap();
        assert_eq!(validate_trusted_path(symlink_path.to_str().unwrap(), &roots), None, "symlink escape");

        let long_dir = (0..5).fold(trusted_dir.path().to_path_buf(), |dir, _| dir.join("d".repeat(250)));
        std::fs::create_dir_all(&long_dir).unwrap();
        std::fs::write(long_dir.join("icon.png"), b"x").unwrap();
        assert_eq!(validate_trusted_path(long_dir.join("icon.png"), &roots), None, "longer than MAX_PATH_BYTES");
    }

    #[test]
    fn an_ordinary_long_styled_body_arrives_whole() {
        let line = "<b>Alice</b> said hello &amp; left a <a href=\"https://example.com/t/1\">link</a>\n";
        let count = 4096 / line.len();
        let spans = [
            text("Alice", true, false, false, None),
            text(" said hello & left a ", false, false, false, None),
            text("link", false, false, false, Some("https://example.com/t/1")),
            text("\n", false, false, false, None),
        ];
        assert_eq!(sanitize_body(&line.repeat(count), &[]), vec![spans; count].concat());

        let plain = "é".repeat(4096 / 2);
        assert_eq!(sanitize_body(&plain, &[]), [text(&plain, false, false, false, None)]);
        // One byte in, the cap lands inside a character.
        let cut = format!("x{}", "é".repeat(4096 / 2 - 1));
        assert_eq!(sanitize_body(&format!("x{plain}"), &[]), [text(&cut, false, false, false, None)]);
    }

    /// Spans that repeat a link, and images behind a short symlink, both outgrow the raw body.
    #[test]
    fn a_body_that_outgrows_its_json_budget_ends_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let roots = [dir.path().canonicalize().unwrap()];
        let long = roots[0].join("d".repeat(250)).join("e".repeat(250)).join("f".repeat(250));
        std::fs::create_dir_all(&long).unwrap();
        std::fs::write(long.join("i.png"), b"x").unwrap();
        let link = roots[0].join("l");
        std::os::unix::fs::symlink(long.join("i.png"), &link).unwrap();
        let images = format!(r#"<img src="{}"/>"#, link.display()).repeat(MAX_BODY_BYTES);
        let body = sanitize_body(&images, &roots);
        let len = serde_json::to_vec(&body).unwrap().len();
        assert!(len <= MAX_BODY_JSON_BYTES + 1 && len > MAX_BODY_JSON_BYTES - 1024, "images: {len} bytes");

        // 175 pairs of small spans, then text of 4-byte characters that the budget cuts.
        let body = sanitize_body(&format!("{}{}", "<b>x</b>\u{1}".repeat(175), "🦀\u{1}".repeat(500)), &[]);
        let len = serde_json::to_vec(&body).unwrap().len();
        assert!(len <= MAX_BODY_JSON_BYTES + 1 && len > MAX_BODY_JSON_BYTES - 6, "text: {len} bytes");
        let Some(NotificationSpan::Text { text, .. }) = body.last() else { panic!("ends in text") };
        assert!(text.starts_with("\u{1}🦀") && text.trim_matches(['🦀', '\u{1}']).is_empty(), "{text:?}");
    }

    #[test]
    fn a_file_uri_that_escapes_or_decodes_badly_gets_no_icon() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("outside.png"), b"x").unwrap();
        std::fs::write(dir.path().join("ok.png"), b"x").unwrap();
        let roots = [dir.path().to_path_buf()];
        let root = dir.path().display();
        let traversal =
            format!("file://{root}/%2e%2e/{}/outside.png", outside.path().file_name().unwrap().to_str().unwrap());
        let bad_name = <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(b"\xff.png".to_vec());
        std::fs::write(dir.path().join(bad_name), b"x").unwrap();
        let non_utf8 = format!("file://{root}/%ff.png");
        std::os::unix::fs::symlink(outside.path().join("outside.png"), dir.path().join("link.png")).unwrap();
        for uri in [traversal, format!("file://{root}/ok.png%00"), non_utf8, format!("file://{root}/link.png")] {
            assert_eq!(validate_trusted_path(hint_path(&uri), &roots), None, "{uri}");
        }
    }

    #[test]
    fn image_data_is_valid_rejects_malformed_images() {
        let mut no_alpha = valid_rgba_image(4, 4);
        no_alpha.has_alpha = false; // channels=4 mismatches
        let mut bad_rowstride = valid_rgba_image(4, 4);
        bad_rowstride.rowstride += 4;
        let mut short_data = valid_rgba_image(4, 4);
        short_data.data.pop();
        let mut sixteen_bit = valid_rgba_image(4, 4);
        sixteen_bit.bits_per_sample = 16;
        for (case, image) in [
            ("oversized", valid_rgba_image(MAX_IMAGE_DIMENSION + 1, 4)),
            ("zero width", valid_rgba_image(0, 4)),
            ("zero height", valid_rgba_image(4, 0)),
            ("channels vs has_alpha", no_alpha),
            ("rowstride", bad_rowstride),
            ("data length", short_data),
            ("non-8-bit sample", sixteen_bit),
        ] {
            assert!(!image_data_is_valid(&image), "{case}");
        }
        assert!(image_data_is_valid(&valid_rgba_image(MAX_IMAGE_DIMENSION, MAX_IMAGE_DIMENSION)));
    }

    /// GdkPixbuf pads each RGB row to 4 bytes and may leave the last row unpadded.
    #[test]
    fn padded_rows_encode_without_their_padding() {
        let row = [1, 2, 3, 4, 5, 6, 7, 8, 9];
        let padded: Vec<u8> = [&row[..], &[0xee; 3], &row[..], &[0xee; 3]].concat();
        let image = |data: Vec<u8>| RawImageData {
            width: 3,
            height: 2,
            rowstride: 12,
            has_alpha: false,
            bits_per_sample: 8,
            channels: 3,
            data,
        };
        for data in [padded.clone(), padded[..21].to_vec()] {
            let image = image(data);
            assert!(image_data_is_valid(&image), "{} bytes", image.data.len());
            let png_bytes = encode_image_data_to_png(&image).expect("encoding must succeed");
            let mut reader = png::Decoder::new(std::io::Cursor::new(png_bytes.as_slice())).read_info().unwrap();
            let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
            let info = reader.next_frame(&mut buf).unwrap();
            assert_eq!(&buf[..info.buffer_size()], [row, row].concat(), "{} bytes", image.data.len());
        }
        for (case, data) in
            [("short last row", padded[..20].to_vec()), ("trailing bytes", [&padded[..], &[0]].concat())]
        {
            assert!(!image_data_is_valid(&image(data)), "{case}");
        }
        let narrow = RawImageData { rowstride: 8, ..image(padded.clone()) };
        assert!(!image_data_is_valid(&narrow), "a rowstride shorter than a row");
        let huge = RawImageData { width: i32::MAX, channels: i32::MAX, ..image(padded) };
        assert!(!image_data_is_valid(&huge), "factors that overflow i32 are refused, not a panic");
    }

    #[test]
    fn resolve_app_icon_refuses_absent_empty_and_relative_icons() {
        // A relative path is neither a theme name nor a validatable path.
        for icon in [None, Some(String::new()), Some("../../etc/passwd".to_string()), Some("icons/app.png".to_string())]
        {
            assert_eq!(resolve_app_icon(icon.clone(), &[]), None, "{icon:?}");
        }
    }

    /// A path still has to earn it, by the same rule every other client-supplied path follows.
    #[test]
    fn resolve_app_icon_validates_a_path_and_accepts_a_file_uri() {
        let root = tempfile::tempdir().expect("tempdir");
        let icon = root.path().join("app.png");
        std::fs::write(&icon, b"not really a png").expect("write");
        let roots = vec![root.path().to_path_buf()];

        let canonical = icon.canonicalize().expect("canonicalize").to_string_lossy().into_owned();
        assert_eq!(resolve_app_icon(Some(icon.to_string_lossy().into_owned()), &roots), Some(canonical.clone()));
        assert_eq!(resolve_app_icon(Some(format!("file://{}", icon.display())), &roots), Some(canonical));

        assert_eq!(resolve_app_icon(Some("/etc/passwd".to_string()), &roots), None, "outside every trusted root");
    }
}
