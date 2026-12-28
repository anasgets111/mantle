//! Where an image lands: the box its cache entry is stored under, and its rect inside a layout box.

use std::path::Path;

use super::decode::is_vector;
use super::{Fit, MAX_DECODE_EDGE};
use crate::geometry::LogicalRect;

/// The box a source is *stored* under, which is not always the box it is drawn into. A vector fit
/// inside its box uses the longest edge, so 24x30 shares the 30x30 slot (ADR-0122). A stretched one's
/// short edge rounds up to a power of two: a tween of it draws the file once a doubling, and the
/// draw, which has no mipmaps, never shrinks it past half. Not under a baked blur, which is in the box's own
/// pixels, nor for a cover, which a worker draws and a still picture wants pixel for pixel.
/// A pin resolves through the same key, or an `image` pointing at an SVG pins 200x40 while the
/// entry sits under 200x200 and `victims` evicts a texture a mapped surface shows (ADR-0183).
/// Vectors are capped at [`MAX_DECODE_EDGE`] as `rasterize_svg` is, so larger boxes share a raster.
pub(super) fn cache_box(path: &Path, box_px: (u32, u32), fit: Fit, blurred: bool) -> (u32, u32) {
    let (width, height) = (box_px.0.max(1), box_px.1.max(1));
    if !is_vector(path) {
        return (width, height);
    }
    let longest = width.max(height);
    let edge = longest.min(MAX_DECODE_EDGE);
    // Its own shape past the cap too, or a cover would crop the wrong part.
    let held = |side: u32| ((u64::from(side) * u64::from(edge) / u64::from(longest)) as u32).max(1);
    match fit {
        Fit::Contain => (edge, edge),
        Fit::Stretch if !blurred => {
            (held(width).next_power_of_two().min(edge), held(height).next_power_of_two().min(edge))
        }
        _ => (held(width), held(height)),
    }
}

/// Image rect inside `box_rect` for its dimensions and [`Fit`]. `Cover` may exceed the box because
/// `layout::paint`'s scissor crops overflow. femtovg clamps outside a paint extent unless
/// `REPEAT_X`/`REPEAT_Y` are set; a smaller rect would smear edge pixels, while `Contain` returns
/// the smaller rect.
pub fn fitted_rect(box_rect: LogicalRect, image_width: f32, image_height: f32, fit: Fit) -> LogicalRect {
    if image_width <= 0.0 || image_height <= 0.0 {
        return box_rect;
    }
    let horizontal = box_rect.width / image_width;
    let vertical = box_rect.height / image_height;
    let scale = match fit {
        Fit::Cover => horizontal.max(vertical),
        Fit::Contain => horizontal.min(vertical),
        Fit::Stretch => return box_rect,
        // One tile at the box's corner; the draw repeats it.
        Fit::Tile => return LogicalRect { width: image_width, height: image_height, ..box_rect },
    };
    let width = image_width * scale;
    let height = image_height * scale;
    LogicalRect {
        x: box_rect.x + (box_rect.width - width) / 2.0,
        y: box_rect.y + (box_rect.height - height) / 2.0,
        width,
        height,
    }
}
