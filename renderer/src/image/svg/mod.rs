//! SVG rasterization, with `currentColor` tinting for symbolic icons (ADR-0072).

mod limits;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use resvg::usvg::{
    Font, FontData, FontKey, FontResolver, FontdbResolver, ImageHrefResolver, ImageKind, Options, Resolvers, Tree,
};

use shared::warn;

use super::decode::{plausible, read_capped, take_capped};
use super::{MAX_DECODE_EDGE, MAX_TILE_EDGE};
use crate::layout::node::{Rgba, byte};
use crate::text::shaping::FontDatabase;
use limits::{MAX_SVG_DEPTH, XmlError, parse_xml, within_recursion_limits};

/// Bytes an SVG source may occupy before it is refused unparsed. `usvg` parses the whole document
/// into a tree with no ceiling of its own, and an icon that is not a few hundred kilobytes is not
/// an icon.
const MAX_SVG_BYTES: u64 = 8 * 1024 * 1024;

/// SVG `<image>` data URLs one document may nest. Each level recurses through usvg and resvg up to
/// 1024 `<g>` deep, and two levels overflowed the main thread's 8 MiB stack in a release build.
const MAX_SVG_NESTING: u32 = 1;

/// Rasterizes with longest edge `box_px`, at most [`MAX_DECODE_EDGE`] as a raster source is, since
/// the box is the config's; or, for `None`, at the document's own size, at most [`MAX_TILE_EDGE`];
/// [`fitted_rect`](super::fitted_rect) handles placement.
/// The `bool` says whether the document asked for a font, so only those pixels go stale when the
/// loaded fonts change; the last field is the document's own size, rounded.
pub(super) fn rasterize_svg(
    path: &Path,
    box_px: Option<u32>,
    tint: Option<Rgba>,
    fonts: &FontDatabase,
) -> Result<(Vec<u8>, u32, u32, bool, super::Natural), String> {
    // Read through a limited reader rather than checking `metadata` and then reading: the file can
    // grow between the two, and the read is what allocates. `usvg` parses whatever it is handed
    // into a tree with no ceiling of its own (see `MAX_SVG_BYTES`).
    let data = read_capped(path, MAX_SVG_BYTES)
        .map_err(|err| format!("{}: {err}", path.display()))?
        .ok_or_else(|| format!("svg is over the {MAX_SVG_BYTES}-byte limit and was not parsed"))?;
    // Inflated before `tinted_svg`, which rewrites bytes.
    let data = plaintext(data, MAX_SVG_BYTES)
        .map_err(|err| format!("{}: {err}", path.display()))?
        .ok_or_else(|| format!("svgz inflates past the {MAX_SVG_BYTES}-byte limit and was not parsed"))?;
    // GTK's recolour for a symbolic icon without `currentColor` (Tela): `!important` beats attributes
    // and inline `style`. One with it (Adwaita) keeps its hard-coded accents.
    // ponytail: `<mask>` fills and `fill="none"` stroke-only shapes get filled too, as GTK does.
    let current = tint.is_some() && uses_current_color(&data);
    let hard_coded = is_symbolic(path) && !current;
    let data = match tint {
        Some(tint) if current => tinted_svg(&data, tint),
        _ => data,
    };
    let style_sheet = tint
        .filter(|_| hard_coded)
        .map(|tint| format!("rect,circle,ellipse,path,polygon,polyline{{fill:#{:06x} !important}}", packed_rgb(tint)));
    // ponytail: SVG text uses the fonts already loaded by Mantle. Assets needing other families
    // declare them in fonts {}; runtime discovery would need to join the shaping worker's queue.
    // Asked at least once per document with text (cached per distinct font, nested SVG images
    // included), even when no face matches. The tree cannot answer instead: usvg drops text it
    // could not lay out, which a later font may fix.
    struct TrackedFonts {
        inner: FontdbResolver,
        asked: AtomicBool,
    }

    impl FontResolver for TrackedFonts {
        fn select_font(&self, font: &Font) -> Option<FontKey> {
            self.asked.store(true, Ordering::Relaxed);
            self.inner.select_font(font)
        }

        fn select_fallback(&self, c: char, font: &Font, used: &[FontKey]) -> Option<FontKey> {
            self.inner.select_fallback(c, font, used)
        }

        fn load(&self, key: FontKey) -> Option<FontData> {
            self.inner.load(key)
        }
    }

    let db = fonts.db.clone();
    let font_resolver = TrackedFonts { inner: FontdbResolver::new(move || db), asked: AtomicBool::new(false) };
    let (nested_budget, depth) = (AtomicU64::new(MAX_SVG_BYTES), AtomicU32::new(0));
    // resvg decodes every embedded raster `Image`, `<use>` copies included, at its native size.
    let pixels = AtomicU64::new(u64::from(MAX_DECODE_EDGE).pow(2));
    let named_a_file = AtomicBool::new(false);
    let options = Options { font_family: fonts.primary_family.clone(), style_sheet, ..Default::default() };
    let resolvers = Resolvers {
        font: &font_resolver,
        // Only `data:` hrefs (ADR-0384): usvg's default reads any path whole, `/dev/zero` or a
        // FIFO included. Its nested parse already refuses file hrefs below the top level.
        image_href: ImageHrefResolver {
            resolve_data: Box::new(|mime, data, options, resolvers| {
                embedded_image(mime, data, options, resolvers, &nested_budget, &pixels, &depth)
            }),
            resolve_string: Box::new(|_, _, _| {
                named_a_file.store(true, Ordering::Relaxed);
                None
            }),
        },
    };
    let (doc, _) = parse_xml(&data, MAX_SVG_BYTES).map_err(|err| match err {
        XmlError::EntityLimit => format!("svg expands entities past the {MAX_SVG_BYTES}-byte limit"),
        XmlError::Parse(err) => err,
    })?;
    if !within_recursion_limits(&doc) {
        return Err(format!(
            "svg nests past {MAX_SVG_DEPTH} elements, cycles <use>, links past its limits, repeats an image or uses an unsupported filter"
        ));
    }
    let tree = Tree::from_xmltree(&doc, &options, &resolvers).map_err(|err| err.to_string())?;
    if named_a_file.load(Ordering::Relaxed) {
        warn!("{:?}: an <image> href that is not a data: URL draws nothing; embed the picture as one", path);
    }
    let size = tree.size();
    let longest = size.width().max(size.height());
    // Check finiteness as well as sign: `<= 0.0` lets NaN reach `scale` and a zero-sized pixmap,
    // producing a worse error farther from the cause.
    if !longest.is_finite() || longest <= 0.0 {
        return Err(format!("svg declares a {}x{} viewport", size.width(), size.height()));
    }
    let edge = box_px.map_or(longest.min(MAX_TILE_EDGE as f32), |edge| edge.min(MAX_DECODE_EDGE) as f32);
    let scale = edge / longest;
    let width = ((size.width() * scale).round() as u32).max(1);
    let height = ((size.height() * scale).round() as u32).max(1);
    let mut pixmap =
        resvg::tiny_skia::Pixmap::new(width, height).ok_or_else(|| format!("no pixmap for {width}x{height}"))?;
    resvg::render(&tree, resvg::tiny_skia::Transform::from_scale(scale, scale), &mut pixmap.as_mut());
    let natural = (size.width().round() as u32, size.height().round() as u32);
    Ok((pixmap.take(), width, height, font_resolver.asked.load(Ordering::Relaxed), natural))
}

/// `data`, inflated if it has the gzip magic, or `None` past `cap`. Inflated here rather than by
/// `usvg::decompress_svgz`, whose `read_to_end` has no ceiling: deflate reaches 1032:1. A second
/// gzip layer is refused, since `Tree::from_data` would hand it to that same `read_to_end`.
fn plaintext(data: Vec<u8>, cap: u64) -> std::io::Result<Option<Vec<u8>>> {
    const GZIP: [u8; 2] = [0x1f, 0x8b];
    match data.starts_with(&GZIP) {
        true => Ok(take_capped(flate2::read::GzDecoder::new(&data[..]), cap)?.filter(|svg| !svg.starts_with(&GZIP))),
        false => Ok((data.len() as u64 <= cap).then_some(data)),
    }
}

/// usvg's default data resolver under a file's caps. A raster is typed by the header `image`
/// sniffs, never the MIME, so the header checked is the one decoded: its edges must pass
/// [`plausible`] and its area comes out of `pixels`. Nested SVG draws on one
/// `budget`, which a refused inflation or entity expansion empties: an image repeated at each
/// level, or by `<use>`, would otherwise multiply what one document can ask for. `depth` counts
/// the nested parses in progress, up to [`MAX_SVG_NESTING`].
#[allow(clippy::rc_buffer)] // usvg's `ImageHrefDataResolverFn` hands over an `Arc<Vec<u8>>`.
fn embedded_image(
    mime: &str,
    data: Arc<Vec<u8>>,
    options: &Options,
    resolvers: &Resolvers<'_>,
    budget: &AtomicU64,
    pixels: &AtomicU64,
    depth: &AtomicU32,
) -> Option<ImageKind> {
    use ::image::{ImageDecoder, ImageFormat, codecs};
    let Ok(format) = ::image::guess_format(&data) else {
        if !matches!(mime, "image/svg+xml" | "text/plain") || depth.load(Ordering::Relaxed) == MAX_SVG_NESTING {
            return None;
        }
        let left = budget.load(Ordering::Relaxed);
        let Some(svg) = plaintext(Arc::unwrap_or_clone(data), left).ok().flatten() else {
            budget.store(0, Ordering::Relaxed);
            return None;
        };
        let (doc, expanded) = match parse_xml(&svg, left) {
            Ok(parsed) => parsed,
            Err(XmlError::EntityLimit) => {
                budget.store(0, Ordering::Relaxed);
                return None;
            }
            Err(XmlError::Parse(_)) => {
                budget.fetch_sub(svg.len() as u64, Ordering::Relaxed);
                return None;
            }
        };
        budget.fetch_sub(expanded.max(svg.len() as u64), Ordering::Relaxed);
        if !within_recursion_limits(&doc) {
            return None;
        }
        depth.fetch_add(1, Ordering::Relaxed);
        let tree = Tree::from_data_nested(&svg, options, resolvers);
        depth.fetch_sub(1, Ordering::Relaxed);
        return tree.ok().map(ImageKind::SVG);
    };
    // Each decoder by name: `ImageReader` would link every enabled one's pixel code for this header.
    let bytes = std::io::Cursor::new(data.as_slice());
    let (kind, (mut width, mut height)): (fn(_) -> _, _) = match format {
        ImageFormat::Png => {
            (ImageKind::PNG, codecs::png::PngDecoder::with_limits(bytes, ::image::Limits::default()).ok()?.dimensions())
        }
        ImageFormat::Jpeg => (ImageKind::JPEG, codecs::jpeg::JpegDecoder::new(bytes).ok()?.dimensions()),
        ImageFormat::Gif => (ImageKind::GIF, codecs::gif::GifDecoder::new(bytes).ok()?.dimensions()),
        ImageFormat::WebP => (ImageKind::WEBP, codecs::webp::WebPDecoder::new(bytes).ok()?.dimensions()),
        _ => return None,
    };
    if format == ImageFormat::Gif {
        // resvg allocates the first frame at its own size, which the gif crate never fits to the
        // screen `image` reports.
        let mut gif = gif::DecodeOptions::new().read_info(data.as_slice()).ok()?;
        let frame = gif.next_frame_info().ok()??;
        width = width.max(u32::from(frame.left) + u32::from(frame.width));
        height = height.max(u32::from(frame.top) + u32::from(frame.height));
    }
    let (width, height) = plausible((width, height))?;
    let area = u64::from(width) * u64::from(height);
    pixels.try_update(Ordering::Relaxed, Ordering::Relaxed, |left| left.checked_sub(area)).ok()?;
    Some(kind(data))
}

/// A `-symbolic` file name, or a theme's `symbolic/` directory (Adwaita), as GTK decides it.
fn is_symbolic(path: &Path) -> bool {
    path.file_stem().is_some_and(|stem| stem.as_encoded_bytes().ends_with(b"-symbolic"))
        || path.components().any(|part| part.as_os_str() == "symbolic")
}

/// `0x00RRGGBB` for [`CacheKey`](super::CacheKey). Drop alpha: CSS `color` is `#RRGGBB`; draw-call `alpha` owns
/// icon transparency, not the SVG.
pub(super) fn packed_rgb(color: Rgba) -> u32 {
    let channel = |v: f32| u32::from(byte(v));
    (channel(color.r) << 16) | (channel(color.g) << 8) | channel(color.b)
}

/// CSS keywords are case-insensitive.
fn uses_current_color(data: &[u8]) -> bool {
    const KEYWORD: &[u8] = b"currentColor";
    data.windows(KEYWORD.len()).any(|w| w.eq_ignore_ascii_case(KEYWORD))
}

/// Replace `currentColor` with `tint`, or leave data untouched without one (ADR-0072). Symbolic
/// icons use two shapes. Breeze/Adwaita ship `<style id="current-color-scheme">` with
/// `color:#232629` on each path's class; Plasma rewrites it at load, and so does this, avoiding
/// near-black icons on dark bars. The other shape has `fill="currentColor"` and no `color`, whose
/// CSS initial value is black; a root presentation attribute wins, replacing one the root already
/// has. Rewrite bytes, not a parse, because `usvg` resolves `currentColor` while building with no
/// earlier hook. `from_utf8`, not lossy conversion, lets `usvg` reject non-UTF-8 input itself.
fn tinted_svg(data: &[u8], tint: Rgba) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(data) else {
        return data.to_vec();
    };
    if !uses_current_color(data) {
        return data.to_vec();
    }
    let hex = format!("#{:06x}", packed_rgb(tint));
    let rewritten = rewrite_color_declarations(text, &hex);
    let Some(at) = rewritten.find("<svg") else { return rewritten.into_bytes() };
    let tag = &rewritten[at..at + rewritten[at..].find('>').unwrap_or(rewritten.len() - at)];
    // A second `color` on the root is a duplicate attribute, which fails the whole parse.
    let (start, end, value) = match root_color_value(tag) {
        Some(value) => (at + value.start, at + value.end, hex),
        None => (at + 4, at + 4, format!(" color=\"{hex}\"")),
    };
    let mut out = String::with_capacity(rewritten.len() + value.len());
    out.push_str(&rewritten[..start]);
    out.push_str(&value);
    out.push_str(&rewritten[end..]);
    out.into_bytes()
}

/// The byte range of the quoted value of `tag`'s own `color` attribute, not `stop-color` or
/// `flood-color`.
fn root_color_value(tag: &str) -> Option<std::ops::Range<usize>> {
    tag.match_indices("color").find_map(|(at, _)| {
        tag[..at].ends_with(char::is_whitespace).then_some(())?;
        let rest = tag[at + "color".len()..].trim_start().strip_prefix('=')?.trim_start();
        let quote = rest.chars().next().filter(|c| matches!(c, '"' | '\''))?;
        let start = tag.len() - rest.len() + 1;
        Some(start..start + tag[start..].find(quote)?)
    })
}

/// Repoint bare CSS `color:` declarations to `hex`, not `stop-color`, `flood-color`, or
/// `lighting-color`, whose paints are not `currentColor`; changing them flattens gradients. The
/// preceding character must not continue an identifier. ponytail: textual matching also rewrites
/// `color:` inside XML comments or attribute values. Upgrade: parse the `<style>` body with a CSS
/// pass, a parser this crate does not want.
fn rewrite_color_declarations(text: &str, hex: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("color:") {
        let after = at + "color:".len();
        let continues_an_identifier =
            rest[..at].chars().next_back().is_some_and(|c| c == '-' || c == '_' || c.is_alphanumeric());
        out.push_str(&rest[..after]);
        if continues_an_identifier {
            rest = &rest[after..];
            continue;
        }
        // Replace the whole value, so spaced and unspaced declarations behave the same.
        let value_len = rest[after..].find([';', '}', '"', '\'']).unwrap_or(rest.len() - after);
        out.push_str(hex);
        rest = &rest[after + value_len..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::tests::GRADIENT_SVG;
    use super::*;

    #[test]
    fn a_kde_symbolic_icon_is_recoloured_through_its_own_stylesheet() {
        // Telegram's Breeze *Light* file bakes its text colour; without toolkit rewriting it is
        // near-black on a dark bar.
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 22 22">
  <defs><style id="current-color-scheme" type="text/css">
      .ColorScheme-Text { color:#232629; }
  </style></defs>
  <path class="ColorScheme-Text" style="fill:currentColor" d="M0 0h1v1h-1z"/>
</svg>"##;
        let out = String::from_utf8(tinted_svg(svg, tint())).unwrap();
        assert!(out.contains("color:#cdd6f4"), "the stylesheet's own declaration is repointed: {out}");
        assert!(!out.contains("#232629"), "and the shipped colour is gone: {out}");
    }

    #[test]
    fn only_a_symbolic_icon_without_current_color_recolours_its_hard_coded_fills() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 2 2"><path fill="#222" style="fill:#333" d="M0 0h2v2h-2z"/></svg>"##;
        let dir = tempfile::tempdir().unwrap();
        let render = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, svg).unwrap();
            rasterize_svg(&path, Some(2), Some(tint()), &FontDatabase::default()).unwrap().0
        };
        assert_eq!(&render("mic-symbolic.svg")[..4], &[0xcd, 0xd6, 0xf4, 0xff]);
        assert_eq!(&render("slack.svg")[..4], &[0x33, 0x33, 0x33, 0xff]);
        let accent = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 2 2" fill="currentColor"><path fill="#ff7800" d="M0 0h2v2h-2z"/></svg>"##;
        let path = dir.path().join("caution-symbolic.svg");
        std::fs::write(&path, accent).unwrap();
        let pixels = rasterize_svg(&path, Some(2), Some(tint()), &FontDatabase::default()).unwrap().0;
        assert_eq!(&pixels[..4], &[0xff, 0x78, 0x00, 0xff], "a currentColor icon keeps its accent");
        let path = dir.path().join("lower-symbolic.svg");
        std::fs::write(&path, accent.replace("currentColor", "currentcolor")).unwrap();
        let pixels = rasterize_svg(&path, Some(2), Some(tint()), &FontDatabase::default()).unwrap().0;
        assert_eq!(&pixels[..4], &[0xff, 0x78, 0x00, 0xff], "`currentcolor` is the same keyword");
        assert!(is_symbolic(Path::new("/i/Adwaita/symbolic/apps/x.svg")));
        assert!(!is_symbolic(Path::new("/i/hicolor/apps/symbolic-ish.svg")));
    }

    #[test]
    fn color_declarations_are_replaced_whole_and_a_gradient_stop_is_left_alone() {
        // `stop-color:` contains `color:`; rewriting it flattens every gradient. The value runs to
        // its terminator, so `color: #232629 ` is replaced whole, with no trimming rules.
        for (input, expected) in [
            (
                "stop-color:#ff0000;color:#232629;flood-color:#00ff00",
                "stop-color:#ff0000;color:#cdd6f4;flood-color:#00ff00",
            ),
            ("{ color: #232629 }", "{ color:#cdd6f4}"),
        ] {
            assert_eq!(rewrite_color_declarations(input, "#cdd6f4"), expected, "{input}");
        }
    }

    /// `#cdd6f4`, so a test asserting on the hex asserts on a value it can read.
    fn tint() -> Rgba {
        Rgba { r: 0xcd as f32 / 255.0, g: 0xd6 as f32 / 255.0, b: 0xf4 as f32 / 255.0, a: 1.0 }
    }
    #[test]
    fn an_svg_rasterizes_opaque_to_its_longest_edge_keeping_its_aspect_ratio() {
        // Exercises resvg (ADR-0055): a tree parsing to nothing renders a transparent pixmap rather
        // than an error, so "it did not fail" proves nothing on its own. A fixture rather than the
        // shipped wallpaper, whose art is free to change without breaking an engine test.
        let dir = tempfile::tempdir().unwrap();
        let svg = dir.path().join("gradient.svg");
        std::fs::write(&svg, GRADIENT_SVG).unwrap();
        let (pixels, width, height, text, natural) =
            rasterize_svg(&svg, Some(128), None, &FontDatabase::default()).expect("the fixture should parse");
        assert!(!text, "a text-free document survives a font change");
        // 1920x1080 viewBox, longest edge 128, preserves the aspect ratio.
        assert_eq!((width, height), (128, 72));
        assert_eq!(natural, (1920, 1080), "the document's own size, not the raster's");
        assert_eq!(pixels.len(), (width * height * 4) as usize);
        let opaque = pixels.as_chunks::<4>().0.iter().filter(|px| px[3] > 0).count();
        assert_eq!(opaque, (width * height) as usize, "the fill covers its whole viewBox");
        // More than one colour proves the gradient survived rather than flattening to its first stop.
        let distinct: std::collections::HashSet<[u8; 3]> =
            pixels.as_chunks::<4>().0.iter().map(|px| [px[0], px[1], px[2]]).collect();
        assert!(distinct.len() > 16, "expected a gradient, got {} colours", distinct.len());
    }

    pub(super) const RED_SVG: &str =
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="2"><rect width="2" height="2" fill="red"/></svg>"#;

    pub(super) fn red_png(width: u32, height: u32) -> Vec<u8> {
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.write_header().unwrap().write_image_data(&[255, 0, 0, 255].repeat((width * height) as usize)).unwrap();
        png
    }

    /// Percent-encoded rather than base64, which this crate has no encoder for.
    pub(super) fn data_url(mime: &str, bytes: &[u8]) -> String {
        use std::fmt::Write;
        bytes.iter().fold(format!("data:{mime},"), |mut url, byte| {
            write!(url, "%{byte:02x}").unwrap();
            url
        })
    }

    pub(super) fn image_doc(href: &str) -> String {
        format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="2"><image href="{href}" width="2" height="2" preserveAspectRatio="none"/></svg>"#
        )
    }

    pub(super) fn rasterize_doc(doc: &str) -> Vec<u8> {
        rasterize_at(doc, 4).unwrap()
    }

    pub(super) const RED: [u8; 4] = [255, 0, 0, 255];
    pub(super) const CLEAR: [u8; 4] = [0; 4];

    /// The top-left pixel of each `href`, drawn 2x2 side by side in one document.
    pub(super) fn side_by_side(hrefs: &[String]) -> Vec<[u8; 4]> {
        let images: String = hrefs
            .iter()
            .enumerate()
            .map(|(i, href)| format!(r#"<image href="{href}" x="{}" width="2" height="2"/>"#, 2 * i))
            .collect();
        let width = 2 * hrefs.len();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("row.svg");
        let doc = format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="2">{images}</svg>"#);
        std::fs::write(&path, doc).unwrap();
        let pixels = rasterize_svg(&path, Some(width as u32), None, &FontDatabase::default()).unwrap().0;
        (0..hrefs.len()).map(|i| pixels.as_chunks::<4>().0[2 * i]).collect()
    }

    pub(super) fn all_red(pixels: &[u8]) -> bool {
        pixels.as_chunks::<4>().0.iter().all(|px| *px == [255, 0, 0, 255])
    }

    pub(super) fn all_clear(pixels: &[u8]) -> bool {
        pixels.iter().all(|&channel| channel == 0)
    }

    #[test]
    fn an_embedded_png_or_svg_image_is_drawn_from_a_data_url() {
        // Without resvg's `raster-images` the `<image>` parses but draws nothing, leaving it clear.
        for href in [
            data_url("image/png", &red_png(2, 2)),
            data_url("image/svg+xml", RED_SVG.as_bytes()),
            data_url("image/svg+xml", &gzip(RED_SVG.as_bytes())),
            data_url("image/svg+xml", image_doc(&data_url("image/png", &red_png(2, 2))).as_bytes()),
        ] {
            assert!(all_red(&rasterize_doc(&image_doc(&href))), "{href}");
        }
    }

    /// A FIFO href would block the read forever, on the Wayland dispatch thread for an inline
    /// `icon`, and `/dev/zero` would read until memory ran out. Joined within a bound, so a
    /// regression fails here rather than hanging the suite.
    #[test]
    fn an_image_href_naming_a_file_is_never_opened() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe.png");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).expect("the test needs a real FIFO");
        let png = dir.path().join("red.png");
        std::fs::write(&png, red_png(2, 2)).unwrap();
        for href in [fifo, png] {
            let doc = image_doc(&href.display().to_string());
            let (sender, receiver) = std::sync::mpsc::channel();
            std::thread::spawn(move || sender.send(rasterize_doc(&doc)));
            let pixels = receiver.recv_timeout(std::time::Duration::from_secs(10)).expect("the load must not block");
            assert!(all_clear(&pixels), "{} was read", href.display());
        }
    }

    #[test]
    fn a_nested_svg_is_held_to_the_size_cap_across_every_image() {
        // A few kilobytes of gzip inflating past the cap.
        let bomb = gzip(&[RED_SVG.as_bytes(), &vec![b' '; MAX_SVG_BYTES as usize]].concat());

        // Each fits alone, the pair does not: the cap is one budget for the whole document, or
        // repeating an image, at each level, multiplies what one file can ask for.
        let half =
            data_url("image/svg+xml", &gzip(&[RED_SVG.as_bytes(), &vec![b' '; MAX_SVG_BYTES as usize / 2]].concat()));
        assert_eq!(side_by_side(&[half.clone(), half]), [RED, CLEAR], "the second is over the budget");

        // A refused inflation spends the budget it inflated, or `<use>` copies of one bomb, each
        // calling the resolver, would inflate the cap again per copy.
        let refused = data_url("image/svg+xml", &bomb);
        assert_eq!(side_by_side(&[refused, data_url("image/svg+xml", RED_SVG.as_bytes())]), [CLEAR, CLEAR]);

        // An entity the guard does not allow is refused at its raw size, not as an overrun. roxmltree
        // keeps the reference in this comment literal, so counting it expanded would over-charge.
        let label = "x".repeat(1100);
        let refs = "&c;".repeat(8000);
        let refused =
            format!("<!DOCTYPE svg [<!ENTITY label '{label}'><!ENTITY c '<!-- &label; -->'>]><svg>{refs}</svg>");
        let refused = data_url("image/svg+xml", refused.as_bytes());
        assert_eq!(side_by_side(&[refused, data_url("image/svg+xml", RED_SVG.as_bytes())]), [CLEAR, RED]);
    }

    pub(super) fn svg(body: &str) -> String {
        format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="2">{body}</svg>"#)
    }

    /// `rasterize_svg` of `doc` at `edge` pixels: `Ok` with its pixels or the refusal.
    pub(super) fn rasterize_at(doc: &str, edge: u32) -> Result<Vec<u8>, String> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.svg");
        std::fs::write(&path, doc).unwrap();
        rasterize_svg(&path, Some(edge), None, &FontDatabase::default()).map(|(pixels, ..)| pixels)
    }

    #[test]
    fn an_svgz_that_inflates_or_an_svg_that_is_oversized_is_refused_before_it_is_allocated_or_parsed() {
        // Deflate reaches 1032:1, so the read cap alone bounds only the file on disk: this one is
        // a few kilobytes and asks for 8MB+1. `usvg::decompress_svgz` would hand over all of it.
        let dir = tempfile::tempdir().unwrap();
        let bomb = dir.path().join("bomb.svgz");
        std::fs::write(&bomb, gzip(&vec![b' '; MAX_SVG_BYTES as usize + 1])).unwrap();
        assert!(std::fs::metadata(&bomb).unwrap().len() < MAX_SVG_BYTES, "the compressed file passes the read cap");
        let err = rasterize_svg(&bomb, Some(24), None, &FontDatabase::default())
            .expect_err("an inflating svgz must be refused");
        assert!(err.contains("inflates past"), "the refusal should say why: {err}");

        let bloated = dir.path().join("huge.svg");
        // One byte over, so the refusal is the size check and not a parse failure.
        std::fs::write(&bloated, vec![b' '; MAX_SVG_BYTES as usize + 1]).unwrap();
        let err = rasterize_svg(&bloated, Some(24), None, &FontDatabase::default())
            .expect_err("an oversized svg must be refused");
        assert!(err.contains("over the"), "the refusal should say why: {err}");
    }

    #[test]
    fn font_usage_is_tracked_for_unmatched_and_nested_svg_text() {
        let dir = tempfile::tempdir().unwrap();
        let asked = |name: &str, doc: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, doc).unwrap();
            rasterize_svg(&path, Some(16), None, &FontDatabase::default()).unwrap().3
        };
        assert!(!asked("rect.svg", RED_SVG), "geometry alone never touches the font resolver");
        let text_svg = svg(r#"<text x="0" y="2">hi</text>"#);
        assert!(asked("text.svg", &text_svg), "text sets the flag even when no font matches");
        let nested = image_doc(&data_url("image/svg+xml", text_svg.as_bytes()));
        assert!(asked("nested.svg", &nested), "text inside a nested SVG image forwards the resolver");
    }

    pub(super) fn gzip(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }
}
