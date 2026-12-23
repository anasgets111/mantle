//! Texture cache for `capture` nodes (ADR-0248). Uploads inline on the canvas-current thread like
//! `ImageCache`, but with no decode step and one entry per node, replaced in place.

use std::collections::HashMap;

use femtovg::renderer::OpenGl;
use femtovg::rgb::FromSlice;
use femtovg::{Canvas, ImageFlags, ImageId, ImageSource, Transform2D};
use wayland_client::protocol::wl_output::Transform;

use crate::geometry::LogicalRect;
use crate::image::{Fit, fitted_rect};
use crate::layout::node::{Affine, CaptureTarget, IDENTITY_AFFINE, compose_affine};
use crate::layout::scene::NodeId;

/// One damaged rectangle in physical buffer pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DamageRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl DamageRect {
    pub fn full(width: u32, height: u32) -> Self {
        DamageRect { x: 0, y: 0, width, height }
    }
}

/// Past this many rects, upload their bounding box instead of each one.
///
/// ponytail: a fixed count, not measured against femtovg's per-call cost. Upgrade: compare areas.
const MERGE_ABOVE: usize = 16;

/// Bounding box over every rect, or `None` for an empty slice.
fn union(rects: &[DamageRect]) -> Option<DamageRect> {
    rects.iter().copied().reduce(|a, b| {
        let (x0, y0) = (a.x.min(b.x), a.y.min(b.y));
        let (x1, y1) = ((a.x + a.width).max(b.x + b.width), (a.y + a.height).max(b.y + b.height));
        DamageRect { x: x0, y: y0, width: x1 - x0, height: y1 - y0 }
    })
}

/// Rects to upload, clipped to `full` because the compositor reports them: each one under
/// [`MERGE_ABOVE`], their union past it, or `full` when none were reported.
pub(crate) fn upload_plan(rects: &[DamageRect], full: DamageRect) -> Vec<DamageRect> {
    if rects.is_empty() {
        return vec![full];
    }
    let rects: Vec<DamageRect> = rects
        .iter()
        .filter(|r| r.x < full.width && r.y < full.height)
        .map(|r| DamageRect { width: r.width.min(full.width - r.x), height: r.height.min(full.height - r.y), ..*r })
        .collect();
    if rects.len() > MERGE_ABOVE {
        return union(&rects).into_iter().collect();
    }
    rects
}

/// wl_shm's `Argb8888` is BGRA in memory on a little-endian machine; femtovg wants RGBA.
fn bgra_to_rgba(pixels: &mut [u8]) {
    pixels.as_chunks_mut::<4>().0.iter_mut().for_each(|pixel| pixel.swap(0, 2));
}

/// `region`, in an output's logical pixels, as fractions of that output's frame, clipped to it
/// (ADR-0263). Fractions need no output scale: a HiDPI buffer multiplies them by its own size.
/// Empty when the region misses the output or its size is unknown.
pub(crate) fn crop_fraction(region: LogicalRect, output: (f32, f32)) -> LogicalRect {
    if output.0 <= 0.0 || output.1 <= 0.0 {
        return LogicalRect::default();
    }
    let x0 = (region.x / output.0).clamp(0.0, 1.0);
    let y0 = (region.y / output.1).clamp(0.0, 1.0);
    let x1 = ((region.x + region.width) / output.0).clamp(0.0, 1.0);
    let y1 = ((region.y + region.height) / output.1).clamp(0.0, 1.0);
    LogicalRect { x: x0, y: y0, width: x1 - x0, height: y1 - y0 }
}

/// Where a point of an upright frame, as fractions of it, sits in a buffer `transform` was applied
/// to. wayland.xml `wl_output.transform`: "The flipped values correspond to an initial flip around
/// a vertical axis followed by rotation", each rotation "counter-clockwise".
fn apply(transform: Transform, (u, v): (f32, f32)) -> (f32, f32) {
    match transform {
        Transform::_90 => (v, 1.0 - u),
        Transform::_180 => (1.0 - u, 1.0 - v),
        Transform::_270 => (1.0 - v, u),
        Transform::Flipped => (1.0 - u, v),
        Transform::Flipped90 => (v, u),
        Transform::Flipped180 => (u, 1.0 - v),
        Transform::Flipped270 => (1.0 - v, 1.0 - u),
        _ => (u, v),
    }
}

/// Whether `transform` turns the buffer a quarter, swapping its width and height.
pub(crate) fn quarter_turn(transform: Transform) -> bool {
    matches!(transform, Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270)
}

/// Where a `width` x `height` buffer draws upright in `box_rect`: the rect filled, and the rect
/// the whole frame is patterned over so that only `crop` (fractions of the upright frame, `None`
/// for all of it) shows, placed by `fit` as if it were the whole image (ADR-0263). `None` for an
/// empty crop, which draws nothing.
///
/// ext-image-copy-capture-v1 `frame.transform` is "the transform that the compositor has applied to
/// the buffer contents", as `wl_surface.set_buffer_transform`'s, whose inverse the compositor
/// "applies [...] whenever it uses the buffer contents". Past `Normal`, the matrix applies that
/// inverse: both rects are then in the buffer's orientation, drawn under it.
pub(crate) fn placement(
    box_rect: LogicalRect,
    width: u32,
    height: u32,
    crop: Option<LogicalRect>,
    fit: Fit,
    transform: Transform,
) -> Option<(LogicalRect, LogicalRect, Option<Transform2D>)> {
    let crop = crop.unwrap_or(LogicalRect { x: 0.0, y: 0.0, width: 1.0, height: 1.0 });
    if crop.is_empty() {
        return None;
    }
    let turned = quarter_turn(transform);
    let (width, height) = if turned { (height, width) } else { (width, height) };
    let fill = fitted_rect(box_rect, crop.width * width as f32, crop.height * height as f32, fit);
    let (frame_width, frame_height) = (fill.width / crop.width, fill.height / crop.height);
    let at = LogicalRect {
        x: fill.x - crop.x * frame_width,
        y: fill.y - crop.y * frame_height,
        width: frame_width,
        height: frame_height,
    };
    if transform == Transform::Normal {
        return Some((fill, at, None));
    }
    // Buffer fractions to the upright frame's, then to `at`: a linear part of only 0 and +-1.
    let inverse = match transform {
        Transform::_90 => Transform::_270,
        Transform::_270 => Transform::_90,
        other => other,
    };
    let (w, h) = if turned { (at.height, at.width) } else { (at.width, at.height) };
    let o = apply(inverse, (0.0, 0.0));
    let (x, y) = (apply(inverse, (1.0, 0.0)), apply(inverse, (0.0, 1.0)));
    let matrix = Transform2D([
        (x.0 - o.0) * at.width / w,
        (x.1 - o.1) * at.height / w,
        (y.0 - o.0) * at.width / h,
        (y.1 - o.1) * at.height / h,
        at.x + o.0 * at.width,
        at.y + o.1 * at.height,
    ]);
    let back = matrix.inverse();
    let (x0, y0) = back.transform_point(fill.x, fill.y);
    let (x1, y1) = back.transform_point(fill.x + fill.width, fill.y + fill.height);
    let fill = LogicalRect { x: x0.min(x1), y: y0.min(y1), width: (x1 - x0).abs(), height: (y1 - y0).abs() };
    Some((fill, LogicalRect { x: 0.0, y: 0.0, width: w, height: h }, Some(matrix)))
}

/// The size, up to the frame's own `full`, a capture is read at: what [`placement`] draws the whole frame
/// over, in the pixels of a target under `matrix`. `full` from half its area up, where a smaller picture
/// saves little and the frame can be drawn as it is.
pub(crate) fn shown_size(
    box_rect: LogicalRect,
    full: (u32, u32),
    crop: Option<LogicalRect>,
    fit: Fit,
    transform: Transform,
    matrix: Affine,
) -> (u32, u32) {
    let Some((_, at, turn)) = placement(box_rect, full.0, full.1, crop, fit, transform) else { return (1, 1) };
    // Along the buffer's own axes: under a quarter turn, an uneven scale stretches the other one.
    let [a, b, c, d, ..] = compose_affine(matrix, turn.map_or(IDENTITY_AFFINE, |turn| turn.0));
    let axis = |length: f32, scale: f32, full: u32| (length * scale).round().max(1.0).min(full as f32) as u32;
    let (width, height) = (axis(at.width, a.hypot(b), full.0), axis(at.height, c.hypot(d), full.1));
    if u64::from(width) * u64::from(height) * 2 >= u64::from(full.0) * u64::from(full.1) {
        return full;
    }
    (width, height)
}

/// The part of a `size` picture that a change to `rect` of its `full` frame reaches, and the part of the
/// frame which that part reads, a pixel wider for the bilinear reads at its edge.
pub(crate) fn covering(rect: DamageRect, full: (u32, u32), size: (u32, u32)) -> (DamageRect, DamageRect) {
    let axis = |at: u32, length: u32, full: u32, size: u32| {
        let ratio = f64::from(full) / f64::from(size);
        let first = (f64::from(at.saturating_sub(1)) / ratio).floor();
        let last = (f64::from(at + length + 1) / ratio).ceil().min(f64::from(size));
        let from = ((first * ratio).floor() - 1.0).max(0.0);
        let to = ((last * ratio).ceil() + 1.0).min(f64::from(full));
        ((first as u32, (last - first) as u32), (from as u32, (to - from) as u32))
    };
    let (x, from_x) = axis(rect.x, rect.width, full.0, size.0);
    let (y, from_y) = axis(rect.y, rect.height, full.1, size.1);
    let part = |x: (u32, u32), y: (u32, u32)| DamageRect { x: x.0, y: y.0, width: x.1, height: y.1 };
    (part(x, y), part(from_x, from_y))
}

/// A desktop read's whole frame, premultiplied BGRA, awaiting upload once a GL context is current
/// (ADR-0039).
pub struct PendingFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

struct Entry {
    image: ImageId,
    /// The captured frame's size, which places it.
    full: (u32, u32),
    /// The texture's own, `full` or the size it is shown at.
    size: (u32, u32),
    /// False for a dma-buf texture, which its swapchain slot owns and reuses.
    owned: bool,
}

/// Per-`capture`-node textures (ADR-0248 decision 6). No pending/failed slots like `ImageCache`: a
/// node with nothing landed yet has no entry and draws nothing.
#[derive(Default)]
pub struct CaptureCache {
    targets: HashMap<NodeId, CaptureTarget>,
    entries: HashMap<NodeId, Entry>,
    pending: HashMap<NodeId, PendingFrame>,
    to_free: Vec<ImageId>,
    /// Nodes [`Self::stage`] was called for since the last [`Self::poll`]: the repaint cue, since a
    /// staged frame changes no `Draw::Capture` field for `DisplayList` equality to notice.
    landed: Vec<NodeId>,
    /// Draw-time crops as fractions of the frame, for a region the protocol cannot crop (ADR-0263).
    crops: HashMap<NodeId, LogicalRect>,
    /// What the compositor applied to each node's buffer; absent is `Normal`.
    transforms: HashMap<NodeId, Transform>,
}

impl CaptureCache {
    /// A changed target must not draw its predecessor while protocol reconciliation catches up.
    pub(crate) fn set_target(&mut self, node: NodeId, target: CaptureTarget) {
        self.targets.insert(node, target);
    }

    pub(crate) fn get_for_target(&self, node: NodeId, target: &CaptureTarget) -> Option<(ImageId, u32, u32)> {
        (self.targets.get(&node) == Some(target)).then(|| self.get(node)).flatten()
    }

    /// Whether `node` has a capture coming and no frame yet: a desktop read waits for one.
    pub(crate) fn awaits(&self, node: NodeId) -> bool {
        self.targets.contains_key(&node) && !self.entries.contains_key(&node)
    }

    /// Schedules a paint even when a dma-buf frame still awaits its first GPU import.
    pub(crate) fn invalidate(&mut self, node: NodeId) {
        self.landed.push(node);
    }

    /// A changed crop is a repaint cue, as a landed frame is.
    pub(crate) fn set_crop(&mut self, node: NodeId, crop: Option<LogicalRect>) {
        let old = match crop {
            Some(crop) => self.crops.insert(node, crop),
            None => self.crops.remove(&node),
        };
        if old != crop {
            self.invalidate(node);
        }
    }

    pub(crate) fn crop(&self, node: NodeId) -> Option<LogicalRect> {
        self.crops.get(&node).copied()
    }

    /// A changed transform is a repaint cue, as a changed crop is.
    pub(crate) fn set_transform(&mut self, node: NodeId, transform: Transform) {
        if self.transforms.insert(node, transform).unwrap_or(Transform::Normal) != transform {
            self.invalidate(node);
        }
    }

    pub(crate) fn transform(&self, node: NodeId) -> Transform {
        self.transforms.get(&node).copied().unwrap_or(Transform::Normal)
    }

    /// Replaces whichever frame is still waiting: a source landing faster than it paints only
    /// shows the latest.
    pub(crate) fn stage(&mut self, node: NodeId, frame: PendingFrame) {
        self.pending.insert(node, frame);
        self.invalidate(node);
    }

    /// Nodes with a frame waiting to be painted. Draining: called once per turn.
    pub fn poll(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.landed)
    }

    /// Whether `node`'s texture is a `size` one of a `full` frame, `owned` or a dma-buf's.
    pub(crate) fn holds(&self, node: NodeId, full: (u32, u32), size: (u32, u32), owned: bool) -> bool {
        // A frame drawn as it is and a picture of one differ in more than size: only the first is swizzled.
        self.entries
            .get(&node)
            .is_some_and(|e| e.owned == owned && e.size == size && (e.full == e.size) == (full == size))
    }

    /// Whether `node` draws a dma-buf's own texture.
    pub(crate) fn borrows(&self, node: NodeId) -> bool {
        self.entries.get(&node).is_some_and(|entry| !entry.owned)
    }

    /// Draws `node` from `image`, a `size` texture of its `full` frame. No repaint cue: a paint calls it.
    pub(crate) fn install(&mut self, node: NodeId, image: ImageId, full: (u32, u32), size: (u32, u32), owned: bool) {
        if let Some(old) = self.entries.insert(node, Entry { image, full, size, owned })
            && old.owned
        {
            self.to_free.push(old.image);
        }
    }

    /// `node`'s own `size` texture of a `full` frame, made if it has none.
    pub(crate) fn picture(
        &mut self,
        canvas: &mut Canvas<OpenGl>,
        node: NodeId,
        full: (u32, u32),
        size: (u32, u32),
    ) -> Option<ImageId> {
        if self.holds(node, full, size, true) {
            let entry = self.entries.get_mut(&node)?;
            entry.full = full;
            return Some(entry.image);
        }
        let image = empty_image(canvas, size)?;
        self.install(node, image, full, size, true);
        Some(image)
    }

    /// Drops a node's texture and any pixels still waiting for one. Freed at the next
    /// [`Self::upload_landed`], the same one-turn lag `ImageCache::release_evicted` accepts.
    pub(crate) fn forget(&mut self, node: NodeId) {
        self.invalidate(node);
        self.targets.remove(&node);
        self.pending.remove(&node);
        self.crops.remove(&node);
        self.transforms.remove(&node);
        if let Some(entry) = self.entries.remove(&node)
            && entry.owned
        {
            self.to_free.push(entry.image);
        }
    }

    pub fn get(&self, node: NodeId) -> Option<(ImageId, u32, u32)> {
        self.entries.get(&node).map(|entry| (entry.image, entry.full.0, entry.full.1))
    }

    pub(crate) fn owes_free(&self) -> bool {
        !self.to_free.is_empty()
    }

    /// Frees textures [`Self::forget`] queued, then uploads every staged frame (ADR-0039).
    pub fn upload_landed(&mut self, canvas: &mut Canvas<OpenGl>) {
        for image in self.to_free.drain(..) {
            canvas.delete_image(image);
        }
        let pending: Vec<(NodeId, PendingFrame)> = self.pending.drain().collect();
        for (node, mut frame) in pending {
            bgra_to_rgba(&mut frame.pixels);
            let size = (frame.width, frame.height);
            let Some(image) = self.picture(canvas, node, size, size) else { continue };
            let pixels = femtovg::imgref::Img::new(frame.pixels.as_rgba(), size.0 as usize, size.1 as usize);
            let _ = canvas.update_image(image, ImageSource::from(pixels), 0, 0);
        }
    }
}

pub(crate) fn empty_image(canvas: &mut Canvas<OpenGl>, (width, height): (u32, u32)) -> Option<ImageId> {
    let flags = ImageFlags::PREMULTIPLIED;
    canvas.create_image_empty(width as usize, height as usize, femtovg::PixelFormat::Rgba8, flags).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nothing refuses a capture for its size: a preview must not go blank because others are shown.
    #[test]
    fn every_capture_shows_however_many_there_are() {
        let (_egl, mut painter) = crate::layout::paint::test_painter(8, 8).expect("captures need headless EGL");
        let mut cache = CaptureCache::default();
        for n in 1..=3 {
            let image = painter.canvas_mut().create_image_empty(8, 8, femtovg::PixelFormat::Rgba8, ImageFlags::empty());
            cache.install(NodeId::test(n), image.unwrap(), (8, 8), (8, 8), true);
            assert!(cache.get(NodeId::test(n)).is_some() && !cache.borrows(NodeId::test(n)), "capture {n}");
        }
        let (image, ..) = cache.get(NodeId::test(1)).unwrap();
        cache.install(NodeId::test(4), image, (8, 8), (8, 8), false);
        assert!(cache.borrows(NodeId::test(4)), "a dma-buf's own texture");
    }

    #[test]
    fn upload_plan_covers_the_damage_within_the_frame() {
        let full = DamageRect::full(200, 100);
        let dmg = |x, y, width, height| DamageRect { x, y, width, height };
        let few = vec![dmg(0, 0, 10, 10), dmg(50, 50, 5, 5)];
        let many: Vec<DamageRect> = (0..=MERGE_ABOVE).map(|i| dmg(i as u32, 0, 1, 1)).collect();
        let past_the_frame = vec![dmg(190, 90, 50, 50), dmg(200, 0, 1, 1), dmg(0, u32::MAX, u32::MAX, u32::MAX)];
        for (rects, expected, case) in [
            (vec![], vec![full], "no damage reported uploads the whole buffer"),
            (few.clone(), few, "a few rects upload individually"),
            (many, vec![dmg(0, 0, MERGE_ABOVE as u32 + 1, 1)], "past the cap rects merge to their bounding box"),
            (past_the_frame, vec![dmg(190, 90, 10, 10)], "rects past the frame are clipped to it"),
        ] {
            assert_eq!(upload_plan(&rects, full), expected, "{case}");
        }
    }

    fn rect(x: f32, y: f32, width: f32, height: f32) -> LogicalRect {
        LogicalRect { x, y, width, height }
    }

    /// A 400x200 frame's top-left quarter (200x100) into a 100x100 box: the crop is placed as if it
    /// were the image, and the whole frame is patterned twice its size, anchored at the fill.
    #[test]
    fn a_crop_is_placed_by_each_fit_as_if_it_were_the_whole_image() {
        let box_rect = rect(10.0, 20.0, 100.0, 100.0);
        let quarter = Some(rect(0.0, 0.0, 0.5, 0.5));
        assert_eq!(
            placement(box_rect, 400, 200, quarter, Fit::Contain, Transform::Normal),
            Some((rect(10.0, 45.0, 100.0, 50.0), rect(10.0, 45.0, 200.0, 100.0), None))
        );
        assert_eq!(
            placement(box_rect, 400, 200, quarter, Fit::Cover, Transform::Normal),
            Some((rect(-40.0, 20.0, 200.0, 100.0), rect(-40.0, 20.0, 400.0, 200.0), None))
        );
        let right_half = Some(rect(0.5, 0.0, 0.5, 1.0));
        assert_eq!(
            placement(box_rect, 400, 200, right_half, Fit::Stretch, Transform::Normal),
            Some((box_rect, rect(-90.0, 20.0, 200.0, 100.0), None))
        );
        let empty = Some(rect(1.0, 0.0, 0.0, 1.0));
        assert_eq!(placement(box_rect, 400, 200, empty, Fit::Contain, Transform::Normal), None, "empty");
    }

    /// Every transform from wayland.xml: the buffer is the upright frame with the transform applied,
    /// a flip around the vertical axis first, then a counter-clockwise turn. So at 90 the upright
    /// top-right corner turns to the buffer's top-left and the bottom-right to its top-right.
    const TRANSFORMS: [Transform; 8] = [
        Transform::Normal,
        Transform::_90,
        Transform::_180,
        Transform::_270,
        Transform::Flipped,
        Transform::Flipped90,
        Transform::Flipped180,
        Transform::Flipped270,
    ];

    /// Where the buffer's top-left and top-right corners draw, as corners of the upright box.
    #[test]
    fn a_transformed_buffer_draws_upright() {
        let (tl, tr, br, bl) = ((10.0, 20.0), (310.0, 20.0), (310.0, 120.0), (10.0, 120.0));
        let expected = [(tl, tr), (tr, br), (br, bl), (bl, tl), (tr, tl), (tl, bl), (bl, br), (br, tr)];
        // The buffer is the 300x100 box's frame, portrait where the transform turns it a quarter.
        let sizes = [(300, 100), (100, 300), (300, 100), (100, 300), (300, 100), (100, 300), (300, 100), (100, 300)];
        let box_rect = rect(10.0, 20.0, 300.0, 100.0);
        for ((transform, (top_left, top_right)), (width, height)) in TRANSFORMS.into_iter().zip(expected).zip(sizes) {
            let (_, at, matrix) = placement(box_rect, width, height, None, Fit::Contain, transform).unwrap();
            let matrix = matrix.unwrap_or_else(Transform2D::identity);
            let land = |x, y| {
                let (x, y) = matrix.transform_point(x, y);
                ((x * 1e3).round() / 1e3, (y * 1e3).round() / 1e3)
            };
            assert_eq!(land(at.x, at.y), top_left, "{transform:?} top-left");
            assert_eq!(land(at.x + at.width, at.y), top_right, "{transform:?} top-right");
        }
    }

    /// The picture has the buffer's own width and height as they show, whichever way the compositor turned
    /// it and however unevenly the node is scaled on top.
    #[test]
    fn a_picture_is_read_at_the_size_its_buffer_shows_at() {
        // 4x along x, 2x along y, then a turn, which changes no length.
        let turn = [0.6, 0.8, -0.8, 0.6, 5.0, 5.0];
        let matrix = compose_affine(turn, [4.0, 0.0, 0.0, 2.0, 0.0, 0.0]);
        for transform in TRANSFORMS {
            let turned = quarter_turn(transform);
            let full = if turned { (1000, 3000) } else { (3000, 1000) };
            let shown = |box_rect, crop, fit| shown_size(box_rect, full, crop, fit, transform, matrix);
            // The upright 3:1 frame in a 30x30 box is 30x10, so 120x20 on screen.
            let expected = if turned { (20, 120) } else { (120, 20) };
            assert_eq!(shown(rect(0.0, 0.0, 30.0, 30.0), None, Fit::Contain), expected, "{transform:?}");
            let expected = if turned { (60, 360) } else { (360, 60) };
            assert_eq!(shown(rect(0.0, 0.0, 30.0, 30.0), None, Fit::Cover), expected, "{transform:?} cover");
            let left_half = Some(rect(0.0, 0.0, 0.5, 1.0));
            let expected = if turned { (60, 240) } else { (240, 60) };
            assert_eq!(shown(rect(0.0, 0.0, 30.0, 30.0), left_half, Fit::Stretch), expected, "{transform:?} region");
        }
        let plain = |width| {
            let (fit, transform) = (Fit::Contain, Transform::Normal);
            shown_size(rect(0.0, 0.0, width, width), (100, 100), None, fit, transform, IDENTITY_AFFINE)
        };
        assert_eq!([plain(0.0), plain(70.0), plain(71.0), plain(900.0)], [(1, 1), (70, 70), (100, 100), (100, 100)]);
    }

    /// Every picture pixel whose average holds a changed one is drawn, from pixels that are all there.
    #[test]
    fn a_change_covers_each_picture_pixel_it_reaches_and_all_they_read() {
        for (full, size) in [(64, 8), (64, 10), (100, 33), (7, 7), (5000, 3)] {
            for (at, width) in (0..full.min(100)).flat_map(|at| [(at, 1), (at, (full - at).min(9))]) {
                let rect = DamageRect { x: at, y: 0, width, height: 1 };
                let (part, from) = covering(rect, (full, 1), (size, 1));
                let ratio = f64::from(full) / f64::from(size);
                for x in 0..size {
                    let (left, right) = (f64::from(x) * ratio, f64::from(x + 1) * ratio);
                    let drawn = (part.x..part.x + part.width).contains(&x);
                    assert!(
                        drawn || right <= f64::from(at) || left >= f64::from(at + width),
                        "{full}->{size} {at}: {x}"
                    );
                    // A pixel more on each side for the bilinear reads there.
                    let there = f64::from(from.x) <= (left - 1.0).max(0.0)
                        && f64::from(from.x + from.width) >= (right + 1.0).min(f64::from(full));
                    assert!(!drawn || there, "{full}->{size} {at}: {x} reads past {from:?}");
                }
                assert!(from.x + from.width <= full && part.x + part.width <= size);
            }
        }
    }
}
