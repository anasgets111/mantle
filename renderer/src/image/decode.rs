//! Off-thread worker pool (`Pool`) and raster image decoding (`decode_raster`, ADR-0122, ADR-0187).

use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};

use ::image::ImageDecoder;
use ::image::metadata::Orientation;
use shared::{debug, error};

use super::budget::{Budget, Charge, Permit};
use super::svg::rasterize_svg;
use super::{
    CacheKey, DECODE_POOL_BYTES, Decoded, Fit, Job, MAX_DECODE_EDGE, MAX_DECODE_WORKERS, MAX_INFLIGHT_DECODES, Natural,
    Pool, thumbnails,
};
use crate::layout::node::Rgba;

/// Why a job was not queued.
#[derive(Debug)]
pub(super) enum Refused {
    Full,
    Disconnected,
}

/// Jobs bounded at [`MAX_INFLIGHT_DECODES`], popped newest first: after a fast scroll the tiles
/// on screen are the last asked for, and the older ones are about to be cancelled.
#[derive(Default)]
pub(super) struct Queue {
    pub(super) state: Mutex<(VecDeque<Job>, bool)>,
    ready: Condvar,
}

impl Queue {
    fn try_push(&self, job: Job) -> Result<(), Refused> {
        let Ok(mut state) = self.state.lock() else { return Err(Refused::Disconnected) };
        if state.0.len() >= MAX_INFLIGHT_DECODES {
            return Err(Refused::Full);
        }
        state.0.push_back(job);
        self.ready.notify_one();
        Ok(())
    }

    /// Blocks for the newest job; `None` once the pool has dropped and the queue is empty.
    fn pop(&self) -> Option<Job> {
        let mut state = self.state.lock().ok()?;
        loop {
            if let Some(job) = state.0.pop_back() {
                return Some(job);
            }
            if state.1 {
                return None;
            }
            state = self.ready.wait(state).ok()?;
        }
    }

    /// Drops `key`'s queued jobs, so a cancelled decode frees its slot and cannot run beside a re-ask.
    pub(super) fn remove(&self, key: &CacheKey) {
        if let Ok(mut state) = self.state.lock() {
            state.0.retain(|job| job.key != *key);
        }
    }

    pub(super) fn close(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.0.clear();
            state.1 = true;
        }
        self.ready.notify_all();
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.jobs.close();
    }
}

/// Each decode worker's stack: twice what the worst SVG `svg`'s limits accept needed in a release
/// build (over 1.5 MiB, under 2), which a test renders on it. Reserved, not committed, until used.
pub(crate) const DECODE_STACK_BYTES: usize = 4 << 20;

impl Pool {
    pub(super) fn try_send(&self, job: Job) -> Result<(), Refused> {
        if Arc::strong_count(&self.jobs) == 1 {
            return Err(Refused::Disconnected);
        }
        self.jobs.try_push(job)
    }

    /// `max_workers` threads at most; zero decodes every request inline.
    pub(super) fn spawn(waker: Option<crate::wake::Waker>, max_workers: usize) -> Self {
        let jobs = Arc::new(Queue::default());
        let (result_tx, results) = std::sync::mpsc::channel();
        let wanted: Arc<Mutex<HashSet<CacheKey>>> = Arc::new(Mutex::new(HashSet::new()));
        let budget = Arc::new(Budget::default());
        let workers =
            std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, MAX_DECODE_WORKERS).min(max_workers);
        let cache_root = thumbnails::cache_dir();
        let mut started = 0;
        for index in 0..workers {
            let jobs = Arc::clone(&jobs);
            let result_tx = result_tx.clone();
            let cache_root = cache_root.clone();
            let waker = waker.clone();
            let wanted = Arc::clone(&wanted);
            let budget = Arc::clone(&budget);
            let thread = std::thread::Builder::new().name(format!("mantle-image-decode-{index}"));
            let spawned = thread.stack_size(DECODE_STACK_BYTES).spawn(move || {
                loop {
                    let Some(job) = jobs.pop() else { return };
                    // The permit is taken inside `decode`, where the source has been chosen and its
                    // size is known; `still_wanted` is re-asked there because a worker can now
                    // wait for room, and an entry can be evicted while it does (ADR-0187).
                    let still_wanted = || wanted.lock().is_ok_and(|wanted| wanted.contains(&job.key));
                    // Nobody is waiting for this any more: the entry was evicted, or the
                    // surface that asked went away. Decoding it would cost a full raster and
                    // land in a slot that `upload_landed` then skips.
                    if !still_wanted() {
                        continue;
                    }
                    let mut result = if job.size_only {
                        Ok(Decoded { delays: Vec::new(), ..Decoded::still(Vec::new(), (0, 0), None, false) })
                    } else {
                        decode(
                            &job.key,
                            job.tint,
                            cache_root.as_deref(),
                            Charge::Waiting(&budget),
                            &still_wanted,
                            job.animation_bytes,
                            &job.fonts,
                        )
                    };
                    // A thumbnail hit does not know the source's size; read it only if asked.
                    if let Ok(decoded) = &mut result
                        && job.wants_size
                        && decoded.natural.is_none()
                    {
                        decoded.natural = header_size(&job.key.path);
                    }
                    if result_tx.send((job.key, result)).is_err() {
                        return;
                    }
                    // After sending, so the woken loop finds it in `poll`.
                    if let Some(waker) = &waker {
                        waker.wake();
                    }
                }
            });
            match spawned {
                Ok(_) => started += 1,
                Err(err) => error!("failed to spawn mantle-image-decode thread: {err}"),
            }
        }
        Pool { jobs, workers: started, results, wanted, budget }
    }
}

/// By extension, not sniffing: icon lookup returns `.svg`, `.svgz` or `.png`, and `shm_icons.rs` writes
/// `.png`. `rasterize_svg` inflates a gzipped `.svgz` itself (ADR-0234).
pub(crate) fn is_vector(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("svg") || ext.eq_ignore_ascii_case("svgz"))
}

/// By extension, like [`is_vector`]. WebP and APNG are told apart by content instead, since most
/// of those files are stills: [`animation::decode_frames`](super::animation::decode_frames) and
/// [`ImageCache::is_animated`](super::ImageCache::is_animated).
pub(crate) fn is_gif(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("gif"))
}

/// A WebP, PNG or APNG, by extension: what [`animation::decode_frames`](super::animation::decode_frames) sniffs for an animation.
pub(super) fn may_animate(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ["webp", "png", "apng"].iter().any(|kind| ext.eq_ignore_ascii_case(kind)))
}

/// Canvas-free load half for pool threads: raster decode/downscale through `thumbnails` when
/// available, or SVG rasterization for `box_px`.
pub(super) fn decode(
    key: &CacheKey,
    tint: Option<Rgba>,
    thumbnails: Option<&Path>,
    charge: Charge<'_>,
    still_wanted: &dyn Fn() -> bool,
    animation_bytes: usize,
    fonts: &crate::text::shaping::FontDatabase,
) -> Result<Decoded, String> {
    let CacheKey { path, box_px, cropped, blur_px, plays, tiled, fit_inside, .. } = key;
    // An SVG rasterizes for `box_px`, not to whatever the file declares, so it is bounded by the
    // request, and by `MAX_DECODE_EDGE` like a raster. `MAX_SVG_BYTES` is what bounds the parse.
    if is_vector(path) {
        // ponytail: a tile rasterizes at its document size, soft past scale 1. Upgrade: key the
        // output scale and rasterize at document size times it.
        let fit = match (*tiled, *cropped, *fit_inside) {
            (true, ..) => Fit::Tile,
            (_, true, _) => Fit::Cover,
            (.., true) => Fit::Contain,
            _ => Fit::Stretch,
        };
        let (pixels, width, height, text, natural) = rasterize_svg(path, *box_px, fit, tint, fonts)?;
        let natural = plausible(natural);
        let pixels = match *tiled {
            true => blur_tile(pixels, width, height, *blur_px),
            false => blur_rgba(pixels, width, height, *blur_px)?,
        };
        return Ok(Decoded::still(pixels, (width, height), natural, text));
    }
    // `blur_px` is never passed on to an animation (ADR-0240): the delta replay `decode_gif` stores keeps
    // only each frame's changed rect, and a blur samples past that rect's edge, so blurring
    // correctly means storing a full frame per delta -- the exact cost the deltas exist to avoid.
    // A `source_blur` on an animated source is silently ignored, matching ADR-0195 decision 7's
    // rule for a capability the config asked for and the pipeline does not have. ponytail: a WebP or
    // APNG is not known to animate until it decodes, so there each `source_blur` value is a slot.
    // Upgrade: re-key a landed animation to blur 0.
    if is_gif(path) {
        return super::animation::decode_gif(path, *box_px, *cropped, *fit_inside, charge, animation_bytes);
    }
    if *plays
        && let Some(animation) =
            super::animation::decode_frames(path, *box_px, *cropped, *fit_inside, charge, animation_bytes)
    {
        return Ok(animation);
    }
    let (mut pixels, mut width, mut height, natural) =
        decode_raster(path, *box_px, *cropped, *fit_inside, thumbnails, charge, still_wanted)?;
    // A downscale already cropped as it resampled; this is for a raster `decode_raster` returns unscaled.
    if *cropped && let Some(kept) = crop_to_box(&pixels, width, height, *box_px) {
        (pixels, width, height) = kept; // drops the uncropped source before the blur
    }
    premultiply(&mut pixels);
    let pixels = match *tiled {
        true => blur_tile(pixels, width, height, *blur_px),
        false => blur_rgba(pixels, width, height, *blur_px)?,
    };
    Ok(Decoded::still(pixels, (width, height), natural, false))
}

/// Centered crop of RGBA8 `pixels` to `box_px`, for the [`Fit::Cover`](super::Fit::Cover) rasters [`stored_size`]
/// scales to *cover* it. The overflow is texture memory `layout::paint`'s scissor discards every
/// frame and nothing samples: 3.2 MiB a piece across 56 wallpapers on a 3440x1440 output.
///
/// Never larger than what it is given: `None` when nothing is cropped, so the caller keeps its buffer and
/// [`fitted_rect`](super::fitted_rect) still letterboxes a small source. The centering is integer where `fitted_rect`'s is float,
/// leaving an odd overflow half a physical pixel off.
pub(super) fn crop_to_box(pixels: &[u8], width: u32, height: u32, box_px: (u32, u32)) -> Option<(Vec<u8>, u32, u32)> {
    let (kept_width, kept_height) = (box_px.0.min(width), box_px.1.min(height));
    if (kept_width, kept_height) == (width, height) {
        return None;
    }
    let (left, top) = ((width - kept_width) / 2, (height - kept_height) / 2);
    Some((super::animation::read_rect(pixels, width, (left, top, kept_width, kept_height)), kept_width, kept_height))
}

/// Scales each RGBA8 pixel's colour by its own alpha, rounding the way a straight-to-premultiplied
/// conversion has to: `(c * a + 127) / 255`, not `c * a / 255`, or every translucent pixel darkens
/// by up to half a level and a large flat region bands visibly.
pub(super) fn premultiply(pixels: &mut [u8]) {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        let alpha = u16::from(pixel[3]);
        if alpha == 255 {
            continue;
        }
        for channel in &mut pixel[..3] {
            let scaled = u16::from(*channel) * alpha + 127;
            *channel = ((scaled + scaled / 255) / 256) as u8;
        }
    }
}

/// Undoes [`premultiply`], to rounding. No channel may exceed its alpha.
pub(super) fn unpremultiply(pixels: &mut [u8]) {
    for [color @ .., alpha] in pixels.as_chunks_mut::<4>().0 {
        if *alpha == 0 {
            continue;
        }
        let alpha = u16::from(*alpha);
        for channel in color {
            *channel = ((u16::from(*channel) * 255 + alpha / 2) / alpha) as u8;
        }
    }
}

/// `image.source_blur` (ADR-0240): a static blur, run once here rather than every repaint because
/// the source it blurs never changes for the life of a decode. `fast_blur`, not the exact
/// `imageops::blur`, whose cost grows with sigma: three box passes cost the same at any sigma.
/// Both need premultiplied input for a non-constant alpha. A no-op for `blur_px == 0`.
fn blur_rgba(pixels: Vec<u8>, width: u32, height: u32, blur_px: u32) -> Result<Vec<u8>, String> {
    if blur_px == 0 {
        return Ok(pixels);
    }
    let image = ::image::RgbaImage::from_raw(width, height, pixels).ok_or("blurred image pixel count is off")?;
    Ok(::image::imageops::fast_blur(&image, blur_px as f32).into_raw())
}

/// [`blur_rgba`] for a tile, which repeats: the same three box passes, reading each row and column
/// modulo the tile, so the blur sees the tiles around it at any width and holds one tile and one
/// line. Box widths are `fast_blur`'s (Kovesi's), so a tile blurs as much as a fitted picture.
fn blur_tile(mut pixels: Vec<u8>, width: u32, height: u32, blur_px: u32) -> Vec<u8> {
    if blur_px == 0 || width == 0 || height == 0 {
        return pixels;
    }
    let (width, height) = (width as usize, height as usize);
    for radius in box_radii(blur_px as f32) {
        (0..height).for_each(|y| wrapped_box(&mut pixels, y * width * 4, 4, width, radius));
        (0..width).for_each(|x| wrapped_box(&mut pixels, x * 4, width * 4, height, radius));
    }
    pixels
}

/// The three box radii approximating a Gaussian of `sigma`, as `image::imageops::fast_blur` picks
/// them (Kovesi, "Fast Almost-Gaussian Filtering", 2010), in its exact float order: a division
/// for its reciprocal rounds the pass count the other way at sigma 30.
fn box_radii(sigma: f32) -> [usize; 3] {
    let ideal = f32::sqrt((12.0 * sigma.powi(2) / 3.0) + 1.0).floor();
    let lower = if ideal % 2.0 == 0.0 { ideal - 1.0 } else { ideal };
    let lower_count = (0.25 * 3.0 * (lower + 3.0) - 3.0 * sigma.powi(2) * (lower + 1.0).recip()).round();
    let radius = |pass: f32| {
        let width = if pass < lower_count { lower } else { lower + 2.0 } as usize;
        (width.saturating_sub(1) / 2) | 1
    };
    [radius(0.0), radius(1.0), radius(2.0)]
}

/// One box pass of `radius` over the `len` RGBA pixels from byte `start`, `step` bytes apart,
/// wrapping at both ends.
fn wrapped_box(pixels: &mut [u8], start: usize, step: usize, len: usize, radius: usize) {
    let line: Vec<[u8; 4]> =
        (0..len).map(|i| std::array::from_fn(|channel| pixels[start + i * step + channel])).collect();
    // The window from `-radius`: whole laps of the line, then the rest, so a radius past the line
    // costs no more than one.
    let span = 2 * radius + 1;
    let (laps, rest) = ((span / len) as u64, span % len);
    let mut sum = [0u64; 4];
    for px in &line {
        (0..4).for_each(|channel| sum[channel] += laps * u64::from(px[channel]));
    }
    for offset in 0..rest {
        let px = line[(offset + len - radius % len) % len];
        (0..4).for_each(|channel| sum[channel] += u64::from(px[channel]));
    }
    for i in 0..len {
        let at = start + i * step;
        (0..4).for_each(|channel| pixels[at + channel] = ((sum[channel] + span as u64 / 2) / span as u64) as u8);
        let (entering, leaving) = (line[(i + radius + 1) % len], line[(i + len - radius % len) % len]);
        (0..4).for_each(|channel| {
            sum[channel] = sum[channel] + u64::from(entering[channel]) - u64::from(leaving[channel])
        });
    }
}

/// `image` scaled to exactly `size` as straight-alpha RGBA8 (ADR-0317), in its decoded pixel type
/// so a JPEG widens to RGBA at the target size, never the source's.
pub(super) fn downscale(image: &mut ::image::DynamicImage, size: (u32, u32)) -> Result<::image::RgbaImage, String> {
    downscale_kept(image, size, size)
}

/// [`downscale`] resampling only the centred `kept` part of `size` that [`crop_to_box`] keeps, so a
/// cover crop never holds the rows it drops: 26.6 MB for a 5120x2880 source in a 3440x1440 box.
/// The samples are the ones a whole downscale takes, and the kernel still reads past the cut.
pub(super) fn downscale_kept(
    image: &mut ::image::DynamicImage,
    size: (u32, u32),
    kept: (u32, u32),
) -> Result<::image::RgbaImage, String> {
    use fast_image_resize::{
        FilterType, IntoImageView, IntoImageViewMut, PixelType, ResizeAlg, ResizeError, ResizeOptions, Resizer, pixels,
    };
    // A kernel of their own for these rare files costs 0.5 MB of binary, and the texture is RGBA8 anyway.
    if matches!(image, ::image::DynamicImage::ImageLumaA16(_) | ::image::DynamicImage::ImageRgba16(_)) {
        *image = image.to_rgba8().into();
    }
    let (width, height) = (kept.0.min(size.0), kept.1.min(size.1));
    // Multiplied before dividing, so an uncropped axis spans the source exactly.
    let source = |stored: u32, of: u32, edge: u32| f64::from(stored) * f64::from(edge) / f64::from(of);
    let (left, top) =
        (source((size.0 - width) / 2, size.0, image.width()), source((size.1 - height) / 2, size.1, image.height()));
    let (wide, high) = (source(width, size.0, image.width()), source(height, size.1, image.height()));
    // An opaque source premultiplies to itself, so skip the source-sized copy fast_image_resize
    // premultiplies into: 59 MB for a 5120x2880 RGBA wallpaper. A transparent pixel ends the scan;
    // one only at the end costs 5 ms.
    let opaque = image.as_rgba8().is_some_and(|rgba| rgba.as_raw().as_chunks::<4>().0.iter().all(|px| px[3] == 255));
    let mut scaled = ::image::DynamicImage::new(width, height, image.color());
    let options = ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
        .crop(left, top, wide, high)
        .use_alpha(!opaque);
    macro_rules! resize {
        ($($pixel:ident)*) => {
            match image.pixel_type() {
                $(Some(PixelType::$pixel) => {
                    match (image.image_view_mut::<pixels::$pixel>(), scaled.image_view_mut::<pixels::$pixel>()) {
                        (Some(from), Some(mut to)) => Resizer::new().resize_typed(&from, &mut to, &options),
                        _ => Err(ResizeError::PixelTypesAreDifferent),
                    }
                })*
                _ => Err(ResizeError::PixelTypesAreDifferent),
            }
        };
    }
    // `image` as a mutable view: the resizer uses that type inside, and a shared one compiles it all twice.
    // Not `Resizer::resize`, which also compiles the float and `i32` types no enabled decoder returns.
    resize!(U8 U8x2 U8x3 U8x4 U16 U16x3).map_err(|err| err.to_string())?;
    Ok(scaled.into_rgba8())
}

/// The largest size with `width`x`height`'s aspect that fits an `edge`-sided square, rounded and
/// never zero: `DynamicImage::thumbnail`'s rule, so thumbnails it cached keep their size.
pub(super) fn fit_inside(width: u32, height: u32, edge: u32) -> (u32, u32) {
    let ratio = (f64::from(edge) / f64::from(width)).min(f64::from(edge) / f64::from(height));
    let scaled = |side: u32| ((f64::from(side) * ratio).round() as u32).max(1);
    (scaled(width), scaled(height))
}

/// Stored raster size for a `box_px` box (ADR-0122): scale by the larger ratio to cover as
/// `Fit::Cover` crops, never upscale a small file. Use the same rule for every `Fit`; `Contain`
/// could be smaller, but one rule keeps one slot per box; `fit_box` fits inside `box_px` instead.
pub(super) fn stored_size(width: u32, height: u32, box_px: (u32, u32), fit_box: bool) -> (u32, u32) {
    if width == 0 || height == 0 || (width <= box_px.0 && height <= box_px.1) {
        return (width, height);
    }
    if fit_box {
        return fit_inside(width, height, box_px.0.min(box_px.1));
    }
    let scale = (box_px.0 as f64 / width as f64).max(box_px.1 as f64 / height as f64);
    if scale >= 1.0 {
        return (width, height);
    }
    (((width as f64 * scale).ceil() as u32).max(1), ((height as f64 * scale).ceil() as u32).max(1))
}

/// Decodes PNG/JPEG/WebP to straight-alpha RGBA8 at [`stored_size`]. Every shrink goes through
/// [`downscale_kept`], which crops a `cropped` raster to the box as it resamples.
///
/// If `thumbnails` has a current thumbnail covering the box, decode it instead of the file. A full
/// decode larger than the size covering its stored raster leaves one behind; a 32px tray icon is
/// never thumbnailed. Write failure logs once and still produces the texture. The last field is
/// the source's own size, unknown on a thumbnail hit.
fn decode_raster(
    path: &Path,
    box_px: (u32, u32),
    cropped: bool,
    fit_box: bool,
    thumbnails: Option<&Path>,
    charge: Charge<'_>,
    still_wanted: &dyn Fn() -> bool,
) -> Result<(Vec<u8>, u32, u32, Option<Natural>), String> {
    // What a downscale to `stored` keeps: the box for a cover crop, else all of it.
    let kept = |stored| if cropped { box_px } else { stored };
    // The smallest current thumbnail covering the box on both axes: a 16:9 source's `normal`
    // 128x72 does not cover a 100x100 box, and drawing it would upscale a wider crop than the
    // first open's. Each slot is past the last one's edge, so at most four; all are stat'd before
    // the decode, so a source changed during it leaves a thumbnail the next open finds stale.
    let mut slots = Vec::new();
    let mut edge = box_px.0.max(box_px.1);
    while let Some(slot) = thumbnails.and_then(|root| thumbnails::Slot::for_file(root, path, (edge, edge))) {
        edge = slot.px + 1;
        let Some((pixels, width, height)) = slot.read_valid().filter(|(_, w, h)| *w >= box_px.0 && *h >= box_px.1)
        else {
            slots.push(slot);
            continue;
        };
        let stored = stored_size(width, height, box_px, fit_box);
        if stored == (width, height) {
            return Ok((pixels, width, height, None));
        }
        let image = ::image::RgbaImage::from_raw(width, height, pixels).ok_or("thumbnail pixel count is off")?;
        let scaled = downscale_kept(&mut ::image::DynamicImage::ImageRgba8(image), stored, kept(stored))?;
        let (width, height) = scaled.dimensions();
        return Ok((scaled.into_raw(), width, height, None));
    }
    // Past the thumbnail branch, so the budget is charged for the source actually decoded and a
    // covering thumbnail is never made to wait for room it does not need (ADR-0187).
    let (mut decoded, _permit) = decode_within_limits(path, MAX_DECODE_EDGE, charge, still_wanted)?;
    let (width, height) = (decoded.width(), decoded.height());
    let (stored_width, stored_height) = stored_size(width, height, box_px, fit_box);
    // Sized to the stored raster rather than the box, so the next open finds one that covers.
    let slot = slots.into_iter().find(|slot| slot.px >= stored_width.max(stored_height));
    // The thumbnail this pass writes is also the best source for the texture, whenever it still
    // covers the stored size: scaling it down beats scaling a 4096x4096 source (27 ms here), and
    // every later open already does.
    let mut covering_thumbnail = None;
    if let Some(slot) = &slot
        && width.max(height) > slot.px
    {
        let thumb = downscale(&mut decoded, fit_inside(width, height, slot.px))?;
        let (thumb_width, thumb_height) = thumb.dimensions();
        if let Err(err) = slot.write(thumb.as_raw(), thumb_width, thumb_height) {
            debug!("{}: thumbnail not written: {err}", path.display());
        }
        // Both axes, because `stored_size` fills the box while `fit_inside` fits inside it: a wide
        // source thumbnails to 128x72 and stores at 228x128, and rescaling from that would be an
        // upscale of a thumbnail rather than a downscale of a photograph.
        if thumb_width >= stored_width && thumb_height >= stored_height {
            covering_thumbnail = Some(::image::DynamicImage::ImageRgba8(thumb));
        }
    }
    let mut decoded = covering_thumbnail.unwrap_or(decoded);
    let rgba = if (stored_width, stored_height) == (decoded.width(), decoded.height()) {
        decoded.into_rgba8()
    } else {
        downscale_kept(&mut decoded, (stored_width, stored_height), kept((stored_width, stored_height)))?
    };
    let (kept_width, kept_height) = rgba.dimensions();
    Ok((rgba.into_raw(), kept_width, kept_height, Some((width, height))))
}

/// The source's size from its header, without decoding pixels. Not free: a JPEG's is a scan of
/// the whole file for its markers, so it runs on a worker and only for a bound `status`.
fn header_size(path: &Path) -> Option<Natural> {
    refuse_irregular(path).ok()?;
    let mut decoder = ::image::ImageReader::open(path).ok()?.with_guessed_format().ok()?.into_decoder().ok()?;
    let (width, height) = decoder.dimensions();
    let turned = matches!(
        orientation(&mut decoder),
        Orientation::Rotate90 | Orientation::Rotate270 | Orientation::Rotate90FlipH | Orientation::Rotate270FlipH
    );
    plausible(if turned { (height, width) } else { (width, height) })
}

/// How the file's EXIF says to turn its pixels upright; unreadable EXIF is none.
fn orientation(decoder: &mut impl ImageDecoder) -> Orientation {
    decoder.orientation().unwrap_or(Orientation::NoTransforms)
}

/// A reported source size only when both edges are in `1..=MAX_DECODE_EDGE`.
pub(super) fn plausible(size: Natural) -> Option<Natural> {
    let edges = 1..=MAX_DECODE_EDGE;
    (edges.contains(&size.0) && edges.contains(&size.1)).then_some(size)
}

/// Reads at most `cap` bytes of `path`, or `None` if the file has more than that.
pub(super) fn read_capped(path: &Path, cap: u64) -> std::io::Result<Option<Vec<u8>>> {
    refuse_irregular(path)?;
    take_capped(std::fs::File::open(path)?, cap)
}

/// Reads at most `cap` bytes of `source`, or `None` past that.
///
/// Reads `cap + 1` so "exactly at the limit" and "over it" are distinguishable, and never
/// allocates more than that however much the source turns out to hold.
pub(super) fn take_capped(source: impl std::io::Read, cap: u64) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read;
    let mut data = Vec::new();
    source.take(cap + 1).read_to_end(&mut data)?;
    Ok((data.len() as u64 <= cap).then_some(data))
}

/// Refuses anything that is not a regular file, before anything tries to open it.
///
/// `File::open` on a FIFO with no writer blocks until one appears, and [`Load::Inline`](super::Load::Inline) -- the
/// default -- opens on the Wayland dispatch thread. One such path is therefore not a failed image
/// but a shell frozen with no way back, which is a far worse outcome than any decode error this
/// module already handles.
///
/// `icons::resolve` returns an absolute name as a path without looking at it, and a config may name
/// any path at all, so the check belongs at the open rather than at one of the callers.
///
/// Stat-then-open leaves a TOCTOU window, the same one
/// `capabilities::notifications::icon::validate_trusted_path` already accepts. It turns "hangs
/// forever" into "hangs only if something wins a race", without an `O_NONBLOCK` fd dance.
pub(crate) fn refuse_irregular(path: &Path) -> std::io::Result<()> {
    if std::fs::metadata(path)?.is_file() {
        return Ok(());
    }
    Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"))
}

/// Decodes one raster file under `max_edge`, upright, charging its pixels to `charge`.
///
/// `max_edge` is [`MAX_DECODE_EDGE`] for a source file, whose size nothing here gets to choose.
/// A caller that already knows what the file is allowed to be passes that instead, and the limit
/// then binds the decoder that produces the pixels rather than a header read of an earlier open:
/// see [`thumbnails::Slot::read_valid`], which validates one open and decodes another, in a
/// directory any process of this user can write between the two.
///
/// The size comes from the decoder rather than from `w * h * 4`, and one decoder serves both the
/// question and the answer. Guessing the output from the dimensions is wrong in both directions:
/// a 16-bit source needs `w * h * 8` and would be admitted on half its true cost, while the RGB8
/// JPEG in the folder this was written for needs `w * h * 3` and would be charged a third more
/// than it takes. `total_bytes` is the number the crate's own `max_alloc` checks, exactly.
pub(super) fn decode_within_limits<'a>(
    path: &Path,
    max_edge: u32,
    charge: Charge<'a>,
    still_wanted: &dyn Fn() -> bool,
) -> Result<(::image::DynamicImage, Option<Permit<'a>>), String> {
    refuse_irregular(path).map_err(|err| format!("{}: {err}", path.display()))?;
    let mut reader = ::image::ImageReader::open(path)
        .map_err(|err| err.to_string())?
        .with_guessed_format()
        .map_err(|err| err.to_string())?;
    let mut limits = ::image::Limits::no_limits();
    limits.max_image_width = Some(max_edge);
    limits.max_image_height = Some(max_edge);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(|err| err.to_string())?;
    let need = decoder.total_bytes();
    // One decode may have the whole pool but not more than it, which keeps the pool a ceiling:
    // an 8192x8192 16-bit source would otherwise be admitted alone at 512 MiB.
    if need > DECODE_POOL_BYTES {
        return Err(format!("decodes to {need} bytes, past the {DECODE_POOL_BYTES}-byte pool budget"));
    }
    // Refused on `need` alone, so a source at the ceiling still decodes alone; see `Budget`.
    let (width, height) = decoder.dimensions();
    let permit = charge.take(2 * need + 4 * u64::from(width) * u64::from(height));
    // Re-asked after the wait, not only before it: waiting is what this added, and an entry can be
    // evicted while a worker sits in `acquire`. Cheap to ask, a whole decode to get wrong.
    if !still_wanted() {
        return Err("evicted while waiting for decode budget".to_string());
    }
    let orientation = orientation(&mut decoder);
    let mut image = ::image::DynamicImage::from_decoder(decoder).map_err(|err| err.to_string())?;
    image.apply_orientation(orientation);
    Ok((image, permit))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{PIL_2X2_RGBA_PNG, key};
    use super::super::{FileVersion, ImageCache, ImageRequest, MAX_SAMPLER_EDGE, STARTING_TEXTURE_BUDGET, fitted_rect};
    use super::*;
    use crate::geometry::LogicalRect;

    #[test]
    fn a_png_decodes_to_the_pixels_it_was_written_with() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("fixture.png");
        std::fs::write(&png, PIL_2X2_RGBA_PNG).unwrap();

        let (pixels, width, height, _) = decode_raster(&png, (2, 2), false, false, None, Charge::Free, &|| true)
            .expect("a PNG decoder must be compiled in");
        assert_eq!((width, height), (2, 2));
        // Straight alpha in Pillow's order: half-transparent green stays 0x00ff00, not
        // premultiplied 0x008000.
        assert_eq!(pixels, vec![255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 255, 0, 0, 0, 0]);
    }

    #[test]
    fn a_raster_is_stored_scaled_down_to_cover_its_box_and_never_up() {
        // 4K into a 16:9 tile: ratios agree.
        assert_eq!(stored_size(3840, 2160, (230, 130), false), (232, 130));
        // Portrait into landscape: the larger width ratio covers.
        assert_eq!(stored_size(1080, 1920, (230, 130), false), (230, 409));
        // Smaller on both edges: untouched.
        assert_eq!(stored_size(16, 16, (24, 24), false), (16, 16));
        // Larger on one edge only: the larger ratio is still under one.
        assert_eq!(stored_size(300, 10, (100, 100), false), (300, 10));
        assert_eq!(stored_size(0, 0, (100, 100), false), (0, 0));
        // Thumbnails fit inside their square instead, and a sliver keeps one pixel.
        assert_eq!(fit_inside(3840, 2160, 128), (128, 72));
        assert_eq!(fit_inside(10_000, 10, 128), (128, 1));
        assert_eq!(
            [(1920, 1080), (2912, 1632), (4096, 1024), (1024, 4096), (5162, 2160), (7680, 4320), (0, 3000), (3000, 0)]
                .map(|(w, h)| stored_size(w, h, (2048, 2048), true)),
            [(1920, 1080), (2048, 1148), (2048, 512), (512, 2048), (2048, 857), (2048, 1152), (0, 3000), (3000, 0)]
        );
    }

    #[test]
    fn a_shader_sampler_caps_its_longer_edge_without_repeating() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.png");
        ::image::RgbaImage::from_pixel(2060, 100, ::image::Rgba([1, 2, 3, 255])).save(&path).unwrap();
        let mut cache = ImageCache::inline();
        let mask = ImageRequest::mask(&path, (MAX_SAMPLER_EDGE, MAX_SAMPLER_EDGE));
        let sampler = cache.key_for(&ImageRequest::sampler(&path));
        let tile = cache.key_for(&ImageRequest { fit: Fit::Tile, ..mask });
        assert!(sampler.fit_inside && !sampler.tiled && !sampler.cropped && tile.fit_inside && tile.tiled);
        assert!(sampler != cache.key_for(&mask) && sampler != tile);
        let decoded = decode(&sampler, None, None, Charge::Free, &|| true, 0, &Default::default()).unwrap();
        assert_eq!((decoded.width, decoded.height), (2048, 99));
    }

    /// ADR-0317. A one-pixel checker of white and transparent black averages to white at half
    /// alpha. Straight-alpha averaging would give grey: the transparent pixels' black would bleed
    /// into every edge a scaled icon has. The white is opaque, then a level short of it, which no
    /// pixel of the source is: only an all-opaque source may skip premultiplying.
    #[test]
    fn a_downscale_averages_its_area_with_alpha_premultiplied() {
        for white in [255, 254] {
            let checker = ::image::RgbaImage::from_fn(16, 16, |x, y| {
                ::image::Rgba(if (x + y) % 2 == 0 { [255, 255, 255, white] } else { [0, 0, 0, 0] })
            });
            let scaled = downscale(&mut ::image::DynamicImage::ImageRgba8(checker), (4, 4)).unwrap();
            assert_eq!(scaled.dimensions(), (4, 4));
            for pixel in scaled.pixels() {
                assert!(pixel.0[..3].iter().all(|&c| c >= 253), "colour stays white: {pixel:?}");
                assert!(pixel.0[3].abs_diff(128) <= 2, "alpha is the area's mean: {pixel:?}");
            }
        }
    }

    /// 16-bit alpha scales as RGBA8: within a level, as drawn, of scaling at full depth.
    #[test]
    fn a_16_bit_alpha_downscale_stays_close_to_one_at_full_depth() {
        use fast_image_resize::{FilterType, ResizeAlg, ResizeOptions, Resizer};
        let noise = |x: u32, y: u32| ((x * 7919) ^ (y * 104_729)) as u16;
        let deep = ::image::ImageBuffer::from_fn(301, 97, |x, y| {
            ::image::Rgba([noise(x, y), noise(y, x), (x * 200) as u16, (y * 670) as u16])
        });
        let deep = ::image::DynamicImage::ImageRgba16(deep);
        let mut full = ::image::DynamicImage::new(61, 20, deep.color());
        let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
        Resizer::new().resize(&deep, &mut full, &options).unwrap();
        let mut full = full.into_rgba8().into_raw();
        let mut ours = downscale(&mut deep.clone(), (61, 20)).unwrap().into_raw();
        premultiply(&mut full);
        premultiply(&mut ours);
        let off = full.iter().zip(&ours).map(|(a, b)| a.abs_diff(*b)).max();
        assert!(off <= Some(1), "off by {off:?}");
    }

    /// A JPEG decodes to RGB8 and scales in it; the RGBA it comes back as is opaque.
    #[test]
    fn an_rgb_downscale_comes_back_opaque_rgba() {
        let rgb = ::image::RgbImage::from_pixel(8, 4, ::image::Rgb([10, 20, 30]));
        let rgba = downscale(&mut ::image::DynamicImage::ImageRgb8(rgb), (4, 2)).unwrap();
        assert_eq!(rgba.dimensions(), (4, 2));
        assert!(rgba.pixels().all(|pixel| pixel.0 == [10, 20, 30, 255]));
    }

    /// A cover downscale resamples only the box, to within a level of what a whole downscale
    /// cropped after has once premultiplied, as upload draws it: the kernel still reads past the
    /// cut, but the cropped coefficient table can round differently (8x10 into 1x6 is off by one).
    /// Straight alpha can be further off where alpha is low; premultiplying scales that back. Noise
    /// and uneven alpha, so a sample a source pixel off would show; the boxes overflow by odd amounts.
    #[test]
    fn a_cover_downscale_crops_as_it_resamples_to_within_a_level_of_cropping_after() {
        let dir = tempfile::tempdir().unwrap();
        let noise = |x: u32, y: u32| ((x * 7919) ^ (y * 104_729)) as u8;
        for ((width, height), boxes) in [((301, 97), &[(50, 31), (40, 40), (61, 13)][..]), ((8, 10), &[(1, 6)])] {
            let path = dir.path().join(format!("noise-{width}.png"));
            let pixel = |x, y| ::image::Rgba([noise(x, y), noise(y, x), x as u8, 255 - y as u8]);
            ::image::RgbaImage::from_fn(width, height, pixel).save(&path).unwrap();
            for &box_px in boxes {
                let (whole, width, height, _) =
                    decode_raster(&path, box_px, false, false, None, Charge::Free, &|| true).unwrap();
                let (mut after, ..) = crop_to_box(&whole, width, height, box_px).expect("the box overflows");
                let (mut during, width, height, _) =
                    decode_raster(&path, box_px, true, false, None, Charge::Free, &|| true).unwrap();
                assert_eq!((width, height), box_px);
                premultiply(&mut after);
                premultiply(&mut during);
                let off = after.iter().zip(&during).map(|(a, b)| a.abs_diff(*b)).max();
                assert!(off <= Some(1), "{box_px:?} is off by {off:?}");
            }
        }
    }

    /// A phone stores a portrait photo as a landscape one plus a tag saying to turn it.
    #[test]
    fn a_jpeg_with_an_orientation_tag_decodes_and_reports_its_size_upright() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("phone.jpg");
        let halves = ::image::GrayImage::from_fn(16, 8, |x, _| ::image::Luma([if x < 8 { 0 } else { 255 }]));
        let mut jpeg = std::io::Cursor::new(Vec::new());
        halves.write_to(&mut jpeg, ::image::ImageFormat::Jpeg).unwrap();
        // An APP1 segment after the start marker: a TIFF directory of one entry, Orientation = 6.
        let mut exif = b"\xff\xe1\x00\x22Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0".to_vec();
        exif.extend([0; 4]);
        jpeg.get_mut().splice(2..2, exif);
        std::fs::write(&path, jpeg.into_inner()).unwrap();

        let (pixels, width, height, natural) =
            decode_raster(&path, (100, 100), false, false, None, Charge::Free, &|| true).unwrap();
        assert_eq!((width, height, natural), (8, 16, Some((8, 16))));
        assert!(pixels[0] < 20 && pixels[pixels.len() - 4] > 235, "the stored left half is the top");
        assert_eq!(header_size(&path), Some((8, 16)));
    }

    #[test]
    fn a_covering_or_stretched_svg_is_drawn_at_no_less_than_its_box() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.svg");
        std::fs::write(&path, super::super::tests::GRADIENT_SVG).unwrap();
        let mut cache = ImageCache::inline();
        let mut size = |fit, box_px| {
            let key = cache.key_for(&ImageRequest { fit, ..ImageRequest::mask(&path, box_px) });
            let decoded = decode(&key, None, None, Charge::Free, &|| true, 0, &Default::default()).unwrap();
            (decoded.width, decoded.height)
        };
        let boxes = [(400, 300), (1920, 1080), (1080, 1920), (60, 400), (120, 400), (7680, 4320)];
        let drawn = boxes.map(|box_px| size(Fit::Cover, box_px));
        // Each box under its own texture, then a tween's under the one that stands in for it.
        for (at, texture) in [(0, 0), (1, 1), (2, 2), (3, 3), (4, 4), (5, 5), (4, 3), (3, 4)] {
            let (width, height) = (boxes[at].0 as f32, boxes[at].1 as f32);
            let (across, down) = (drawn[texture].0 as f32, drawn[texture].1 as f32);
            let shown = fitted_rect(LogicalRect { x: 0.0, y: 0.0, width, height }, across, down, Fit::Cover);
            let right = (width / 1920.0).max(height / 1080.0);
            let zoom = (shown.width / across) * (across / 1920.0).max(down / 1080.0) / right;
            assert!((zoom - 1.0).abs() < 0.01, "{:?} from {:?} is zoomed {zoom}", boxes[at], drawn[texture]);
            assert!(at != texture || down + 0.5 >= shown.height, "{:?} is enlarged from {down}", boxes[at]);
        }
        assert_eq!(drawn[1], boxes[1], "a still picture of the box's shape is drawn pixel for pixel");
        assert_eq!(drawn[2], (3413, 1920), "whole, so its box may change shape");
        assert_eq!(size(Fit::Cover, (20_000, 10_000)), (8192, 4608), "held to the decode limit");
        assert_eq!(size(Fit::Stretch, (108, 192)), (128, 192));
        assert_eq!(size(Fit::Contain, (200, 200)), (200, 113));
    }

    /// A mask decodes inline, so a box tweening its height must not draw the file every frame.
    #[test]
    fn a_stretched_svg_shares_its_raster_between_near_heights() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mask.svg");
        std::fs::write(&path, super::super::tests::GRADIENT_SVG).unwrap();
        let mut cache = ImageCache::inline();
        let mut slots = |blur_px, heights: std::ops::RangeInclusive<u32>| {
            let request = |h| ImageRequest { blur_px, ..ImageRequest::mask(&path, (600, h)) };
            heights.map(|h| cache.key_for(&request(h))).collect::<HashSet<_>>().len()
        };
        assert_eq!(slots(0, 1..=600), 11, "one a doubling, then the box's own width");
        assert_eq!(slots(8, 257..=512), 256, "a baked blur is in the box's own pixels");
    }

    /// Four boxes of its middle, as `fitted_rect` places a texture that overflows its box.
    #[test]
    fn a_covering_svg_of_an_extreme_shape_keeps_its_middle() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thirds.svg");
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="10">
            <rect width="120" height="10" fill="red"/><rect x="40" width="40" height="10" fill="blue"/></svg>"#;
        std::fs::write(&path, svg).unwrap();
        let mut cache = ImageCache::inline();
        let key = cache.key_for(&ImageRequest { fit: Fit::Cover, ..ImageRequest::mask(&path, (40, 40)) });
        let decoded = decode(&key, None, None, Charge::Free, &|| true, 0, &Default::default()).unwrap();
        assert_eq!((decoded.width, decoded.height), (160, 40));
        assert!(decoded.base.as_chunks::<4>().0.iter().all(|px| *px == [0, 0, 255, 255]));
    }

    /// ADR-0187's 6024x3401 wallpaper, 78 MiB of RGBA. Solid colour keeps the fixture small and the
    /// encode near instant.
    #[test]
    fn a_source_past_one_workers_old_share_of_the_budget_decodes_and_gives_its_bytes_back() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("wallpaper.png");
        ::image::RgbaImage::from_pixel(6024, 3401, ::image::Rgba([7, 9, 11, 255])).save(&big).unwrap();

        let pixels = 6024_u64 * 3401 * 4;
        assert!(pixels < DECODE_POOL_BYTES, "the fixture must be inside the pool budget");

        let budget = Budget::default();
        let decoded = decode_within_limits(&big, MAX_DECODE_EDGE, Charge::Waiting(&budget), &|| true);
        let (image, permit) = decoded.expect("a source inside the pool budget must decode");
        assert_eq!((image.width(), image.height()), (6024, 3401));
        assert_eq!(*budget.in_flight.lock().unwrap(), 3 * pixels, "held for the caller's scaling");
        drop(permit);
        assert_eq!(*budget.in_flight.lock().unwrap(), 0, "and given back with it");

        // And the wait's own hazard: an entry evicted while its worker sat in `acquire` must not
        // then be decoded into a slot that has gone away.
        assert!(
            decode_within_limits(&big, MAX_DECODE_EDGE, Charge::Free, &|| false).is_err(),
            "a decode nobody wants any more must be abandoned rather than paid for"
        );
    }

    #[test]
    fn a_source_wider_than_the_decode_limit_is_refused_rather_than_allocated_for() {
        // The point of the limit: a thumbnail-sized request used to pay for the whole surface
        // first, four workers at a time. One pixel tall keeps this test cheap while still being
        // genuinely over the edge limit, which is what the decoder checks.
        let dir = tempfile::tempdir().unwrap();
        let wide = dir.path().join("wide.png");
        ::image::RgbaImage::from_pixel(MAX_DECODE_EDGE + 1, 1, ::image::Rgba([1, 2, 3, 255])).save(&wide).unwrap();
        assert!(
            decode_within_limits(&wide, MAX_DECODE_EDGE, Charge::Free, &|| true).is_err(),
            "a source past MAX_DECODE_EDGE must not be decoded"
        );

        // The limit a caller supplies binds the same way, and this is the one that matters:
        // `thumbnails::Slot::read_valid` validates one open of a shared cache file and decodes
        // another, so the header it checked is not evidence about the pixels it gets.
        let swapped = dir.path().join("swapped.png");
        ::image::RgbaImage::from_pixel(200, 200, ::image::Rgba([1, 2, 3, 255])).save(&swapped).unwrap();
        assert!(
            decode_within_limits(&swapped, 128, Charge::Free, &|| true).is_err(),
            "a 128px slot must not decode a 200px file, however valid it looked a moment ago"
        );
        assert!(decode_within_limits(&swapped, 256, Charge::Free, &|| true).is_ok());
    }

    #[test]
    fn a_pool_decode_leaves_a_thumbnail_behind_and_the_next_one_reads_it_instead_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.png");
        ::image::RgbaImage::from_pixel(400, 200, ::image::Rgba([10, 20, 30, 255])).save(&big).unwrap();
        let cache = dir.path().join("cache");

        let (_, width, height, _) =
            decode_raster(&big, (100, 100), false, false, Some(&cache), Charge::Free, &|| true).unwrap();
        assert_eq!((width, height), (200, 100), "the texture is the box's, whatever the thumbnail is");
        // A `normal` 128x64 would not cover the 100x100 box, so the slot is the stored size's.
        let slot = thumbnails::Slot::for_file(&cache, &big, (200, 100)).unwrap();
        let (_, thumb_width, thumb_height) = slot.read_valid().expect("a `large` thumbnail was written");
        assert_eq!((thumb_width, thumb_height), (256, 128));
        let (_, width, height, natural) =
            decode_raster(&big, (100, 100), false, false, Some(&cache), Charge::Free, &|| true).unwrap();
        assert_eq!((width, height, natural), (200, 100, None), "the next open draws the thumbnail, at the same size");

        // Another program's `normal` thumbnail, which cannot cover the box, is passed over.
        let normal = thumbnails::Slot::for_file(&cache, &big, (100, 100)).unwrap();
        normal.write(&[9, 8, 7, 255].repeat(128 * 64), 128, 64).unwrap();
        let (_, width, height, _) =
            decode_raster(&big, (100, 100), false, false, Some(&cache), Charge::Free, &|| true).unwrap();
        assert_eq!((width, height), (200, 100), "a 128x64 thumbnail drawn into a 100x100 cover box is upscaled");

        std::fs::remove_file(&big).unwrap();
        assert!(
            decode_raster(&big, (100, 100), false, false, Some(&cache), Charge::Free, &|| true).is_err(),
            "no source, no mtime, no slot"
        );
    }

    /// The failure this prevents is not a bad image but a frozen shell: `File::open` on a FIFO with
    /// no writer blocks forever, and `Load::Inline` opens on the Wayland dispatch thread.
    #[test]
    fn a_fifo_is_refused_rather_than_opened() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("icon.png");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).expect("the test needs a real FIFO");

        // Both open paths must refuse it. Neither call may block, which is what this asserts by
        // returning at all.
        assert!(
            decode_within_limits(&fifo, MAX_DECODE_EDGE, Charge::Free, &|| true).is_err(),
            "a FIFO must not reach the decoder"
        );
        assert!(read_capped(&fifo, 1024).is_err(), "nor the SVG reader");

        // A regular file at the same name still works, so the guard refuses the type, not the path.
        let real = dir.path().join("real.svg");
        std::fs::write(&real, b"<svg/>").unwrap();
        assert!(read_capped(&real, 1024).unwrap().is_some());
    }

    /// A tile blurs as one tile of an endless plane: the same as the top-left tile of a blurred 2x2
    /// mosaic of it, past a blur wider than the tile. Not square, so a swapped axis shows.
    #[test]
    fn a_tile_blurs_as_its_own_mosaic_does() {
        let (w, h) = (8u32, 7u32);
        let shade = |x: u32, y: u32| [(x * 31) as u8, (y * 43) as u8, ((x + y) * 17) as u8, 255];
        let plane = |times: u32| -> Vec<u8> {
            (0..h * times)
                .flat_map(|y| (0..w * times).map(move |x| (x, y)))
                .flat_map(|(x, y)| shade(x % w, y % h))
                .collect()
        };
        for blur in [1, 3, 20] {
            let tile = blur_tile(plane(1), w, h, blur);
            let mosaic = blur_tile(plane(2), 2 * w, 2 * h, blur);
            assert_eq!(tile, super::super::animation::read_rect(&mosaic, 2 * w, (0, 0, w, h)), "blur {blur}");
            assert_ne!(tile, plane(1), "blur {blur} changes the tile");
        }
    }

    #[test]
    fn a_translucent_raster_or_animation_decodes_premultiplied() {
        let dir = tempfile::tempdir().unwrap();
        let clear = ::image::RgbaImage::from_pixel(4, 4, ::image::Rgba([200, 100, 0, 128]));
        let still = dir.path().join("still.png");
        clear.save(&still).unwrap();
        let red = ::image::RgbaImage::from_pixel(4, 4, ::image::Rgba([255, 0, 0, 128]));
        let moving = super::super::animation::tests::apng_fixture(
            dir.path(),
            "moving.png",
            &[clear.into_raw(), red.into_raw()],
            &[50; 2],
        );
        for path in [still, moving] {
            let key = CacheKey { plays: true, ..key(&path, 4, FileVersion::read(&path)) };
            let run = || decode(&key, None, None, Charge::Free, &|| true, STARTING_TEXTURE_BUDGET, &Default::default());
            let decoded = run().unwrap();
            assert_eq!(decoded.base[..4], [100, 50, 0, 128], "{}", path.display());
            for delta in &decoded.deltas {
                assert_eq!(delta.rgba(&mut Vec::new())[..4], [128, 0, 0, 128]);
            }
        }
    }

    /// ADR-0240. `blur_px == 0` must be a true no-op: `physical_blur` in `layout::paint` floors at
    /// 0 rather than [`physical_edge`](crate::layout::paint::physical_edge)'s 1 for exactly this
    /// reason, and this is the decode-side half of that guarantee.
    #[test]
    fn source_blur_softens_a_hard_edge_and_zero_leaves_it_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edge.png");
        let (w, h) = (8u32, 8u32);
        let half = |x: u32, _: u32| ::image::Rgba(if x < w / 2 { [0, 0, 0, 255] } else { [255; 4] });
        ::image::RgbaImage::from_fn(w, h, half).save(&path).unwrap();

        let sharp = key(&path, w, FileVersion::read(&path));
        let blurred = CacheKey { blur_px: 3, ..sharp.clone() };
        let fonts = crate::text::shaping::FontDatabase::default();
        let a = decode(&sharp, None, None, Charge::Free, &|| true, STARTING_TEXTURE_BUDGET, &fonts).unwrap();
        let b = decode(&blurred, None, None, Charge::Free, &|| true, STARTING_TEXTURE_BUDGET, &fonts).unwrap();

        // The last black pixel before the edge, on the middle row.
        let at = ((h / 2 * w + w / 2 - 1) * 4) as usize;
        assert_eq!(a.base[at], 0, "source_blur = 0 leaves the hard edge untouched");
        assert!(b.base[at] > 0 && b.base[at] < 255, "source_blur = 3 softens across it, got {}", b.base[at]);
    }
}
