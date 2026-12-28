//! Dominant colours of an image (ADR-0249).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use material_colors::color::Rgb;
use material_colors::quantize::{Quantizer, QuantizerCelebi, QuantizerMap, QuantizerWu};

use super::MAX_DECODE_EDGE;
use super::budget::Charge;
use super::decode::{decode_within_limits, downscale, fit_inside, unpremultiply};
use super::svg::rasterize_svg;
use super::{Fit, icons, is_vector, thumbnails};
use crate::text::shaping::FontDatabase;

/// Material's quantizers (ADR-0249, ADR-0319).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Method {
    /// Wu, then WSMeans k-means in Lab.
    Celebi,
    /// Wu alone.
    Wu,
}

impl Method {
    pub(crate) const NAMES: [(&str, Method); 2] = [("celebi", Method::Celebi), ("wu", Method::Wu)];
}

/// What a call quantizes.
pub(crate) enum Source {
    File(PathBuf),
    /// [`icons::resolve`]'s names.
    Icon(Arc<[String]>),
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Source::File(path) => write!(f, "{}", path.display()),
            Source::Icon(names) => write!(f, "icon {names:?}"),
        }
    }
}

/// [`quantize_file`] of the file `source` names now, an icon looked up at the size it is counted at.
pub(crate) fn quantize(
    source: &Source,
    depth: u8,
    method: Method,
    rescale_size: u32,
    cache_root: Option<&Path>,
) -> Result<Vec<(u32, Rgb)>, String> {
    match source {
        Source::File(path) => quantize_file(path, depth, method, rescale_size, cache_root),
        Source::Icon(names) => {
            let path = icons::resolve(names, vector_edge(rescale_size), 1.0).ok_or("no icon of that name")?;
            quantize_file(&path, depth, method, rescale_size, cache_root)
        }
    }
}

/// The longest edge an SVG is drawn at: it has no pixel size of its own for `rescale` 0 to mean.
fn vector_edge(rescale_size: u32) -> u32 {
    if rescale_size == 0 { icons::MAX_THEME_EDGE } else { rescale_size.min(icons::MAX_THEME_EDGE) }
}

/// `(pixel count, colour)` pairs, most common first. `rescale_size` 0 skips the downscale.
fn quantize_file(
    path: &Path,
    depth: u8,
    method: Method,
    rescale_size: u32,
    cache_root: Option<&Path>,
) -> Result<Vec<(u32, Rgb)>, String> {
    let rgba = load_rgba(path, rescale_size, cache_root)?;
    let pixels: Vec<Rgb> = rgba.pixels().filter(|p| p.0[3] != 0).map(|p| Rgb::new(p.0[0], p.0[1], p.0[2])).collect();
    if pixels.is_empty() {
        return Err("no opaque pixels to quantize".to_string());
    }

    let max_colors = 1usize << depth;
    let mut colors: Vec<(u32, Rgb)> = match method {
        Method::Celebi => QuantizerCelebi::quantize(&pixels, max_colors)
            .color_to_count
            .into_iter()
            .map(|(rgb, count)| (count, rgb))
            .collect(),
        Method::Wu => {
            // Wu returns only its palette (every count 0), so each distinct colour joins its nearest entry.
            let mut palette: Vec<(u32, Rgb)> =
                QuantizerWu::quantize(&pixels, max_colors).color_to_count.into_keys().map(|rgb| (0, rgb)).collect();
            for (rgb, count) in QuantizerMap::quantize(&pixels, max_colors).color_to_count {
                let nearest = palette.iter_mut().min_by_key(|(_, p)| distance(*p, rgb)).expect("a non-empty image");
                nearest.0 += count;
            }
            palette.retain(|(count, _)| *count > 0);
            palette
        }
    };
    // The map's order is a hash order; the colour breaks count ties so the result is stable.
    colors.sort_unstable_by_key(|(count, rgb)| (std::cmp::Reverse(*count), rgb.as_u32()));
    Ok(colors)
}

fn distance(a: Rgb, b: Rgb) -> i32 {
    [(a.red, b.red), (a.green, b.green), (a.blue, b.blue)]
        .into_iter()
        .map(|(x, y)| (i32::from(x) - i32::from(y)).pow(2))
        .sum()
}

/// Prefers a thumbnail already on disk that covers `rescale_size`.
fn load_rgba(path: &Path, rescale_size: u32, cache_root: Option<&Path>) -> Result<::image::RgbaImage, String> {
    if is_vector(path) {
        // ponytail: no fonts, so an SVG's `<text>` is not counted; pass the shaping worker's if an icon needs it.
        let edge = vector_edge(rescale_size);
        let (mut pixels, width, height, ..) =
            rasterize_svg(path, (edge, edge), Fit::Contain, None, &FontDatabase::default())?;
        unpremultiply(&mut pixels);
        return ::image::RgbaImage::from_raw(width, height, pixels).ok_or_else(|| "svg pixel count is off".to_string());
    }
    // Each slot is past the last one's edge, so at most four.
    let mut edge = rescale_size;
    while rescale_size > 0
        && let Some(slot) = cache_root.and_then(|root| thumbnails::Slot::for_file(root, path, (edge, edge)))
    {
        edge = slot.px + 1;
        if let Some((raw, width, height)) = slot.read_valid()
            && let Some(image) = ::image::RgbaImage::from_raw(width, height, raw)
        {
            return rescaled(image.into(), rescale_size);
        }
    }
    let (decoded, _permit) = decode_within_limits(path, MAX_DECODE_EDGE, Charge::Free, &|| true)?;
    rescaled(decoded, rescale_size)
}

fn rescaled(mut decoded: ::image::DynamicImage, rescale_size: u32) -> Result<::image::RgbaImage, String> {
    if rescale_size > 0 && decoded.width().max(decoded.height()) > rescale_size {
        let size = fit_inside(decoded.width(), decoded.height(), rescale_size);
        return downscale(&mut decoded, size);
    }
    Ok(decoded.into_rgba8())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(hex: u32) -> Rgb {
        Rgb::from_u32(hex)
    }

    fn save(name: &str, image: ::image::RgbaImage) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        image.save(&path).unwrap();
        (dir, path)
    }

    #[test]
    fn a_larger_thumbnail_is_used_and_rescaled_when_the_smallest_is_missing() {
        let (dir, path) = save("source.png", ::image::RgbaImage::from_pixel(600, 300, ::image::Rgba([0, 0, 255, 255])));
        let slot = thumbnails::Slot::for_file(dir.path(), &path, (512, 512)).unwrap();
        slot.write(&[255, 0, 0, 255].repeat(512 * 256), 512, 256).unwrap();
        let colors = |rescale| quantize_file(&path, 3, Method::Wu, rescale, Some(dir.path())).unwrap();
        assert_eq!(colors(128), vec![(128 * 64, rgb(0xFF0000))]);
        assert_eq!(colors(600), vec![(600 * 300, rgb(0x0000FF))], "no thumbnail covers it");
        assert_eq!(colors(0), vec![(600 * 300, rgb(0x0000FF))]);
    }

    /// A `rescale` of 0 or past the cap draws at the cap, whatever size the document claims.
    #[test]
    fn an_svg_gives_its_own_colour_at_a_bounded_size_whatever_its_alpha() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("icon.svg");
        let quantize = |size: &str, rescale| {
            let svg = format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg" {size}>
                <rect width="50%" height="50%" fill="#ff0000"/>
                <rect y="50%" width="50%" height="50%" fill="#ff0000" fill-opacity="0.3"/></svg>"##
            );
            std::fs::write(&path, svg).unwrap();
            quantize_file(&path, 3, Method::Wu, rescale, None)
        };
        // The transparent right half is not counted, and the faint quarter is not a darker red.
        assert_eq!(quantize(r#"viewBox="0 0 8 8""#, 128).unwrap(), vec![(64 * 128, rgb(0xFF0000))]);
        for rescale in [0, u32::MAX] {
            let huge = quantize(r#"viewBox="0 0 1048576 1048576""#, rescale).unwrap();
            assert_eq!(huge, vec![(256 * 512, rgb(0xFF0000))]);
        }
        assert!(quantize(r#"width="0" height="0""#, 0).is_err());
    }

    #[test]
    fn two_colours_come_back_most_common_first_with_ties_by_colour() {
        let mut image = ::image::RgbaImage::from_pixel(4, 2, ::image::Rgba([0, 0, 255, 255]));
        for x in 0..3 {
            image.put_pixel(x, 0, ::image::Rgba([255, 0, 0, 255]));
        }
        let (_dir, path) = save("two.png", image);
        for (_, method) in Method::NAMES {
            let colors = quantize_file(&path, 3, method, 0, None).unwrap();
            assert_eq!(colors, vec![(5, rgb(0x0000FF)), (3, rgb(0xFF0000))], "{method:?}");
        }

        let tied = ::image::RgbaImage::from_fn(4, 2, |x, _| {
            ::image::Rgba(if x < 2 { [255, 0, 0, 255] } else { [0, 0, 255, 255] })
        });
        let (_dir, path) = save("tied.png", tied);
        let colors = quantize_file(&path, 3, Method::Wu, 0, None).unwrap();
        assert_eq!(colors, vec![(4, rgb(0x0000FF)), (4, rgb(0xFF0000))]);
    }
}
