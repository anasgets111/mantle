//! The shm path both protocols share: format choice and the negotiated buffer (ADR-0248 decision 3).

use smithay_client_toolkit::shm::slot::{Buffer, SlotPool};

use super::*;

/// A capture's negotiated shm buffer, reused across frames while size, stride and format match
/// (ADR-0248 decision 3).
///
/// ponytail: one buffer, not a double-buffer swapchain; correct only because pacing admits one
/// frame in flight per source. Upgrade if a later phase allows more.
pub(super) struct NegotiatedBuffer {
    pool: SlotPool,
    pub(super) buffer: Buffer,
    pub(super) width: u32,
    pub(super) height: u32,
    stride: u32,
    format: wl_shm::Format,
    /// Holds a whole frame: false from its creation until one lands.
    pub(super) landed: bool,
    /// [`Self::rows`] of a `Bgr888` frame, widened.
    widened: Vec<u8>,
}

impl NegotiatedBuffer {
    pub(super) fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub(super) fn has_alpha(&self) -> bool {
        self.format == wl_shm::Format::Argb8888
    }

    /// The landed BGRX pixels, their size and their row stride in bytes.
    ///
    /// ponytail: a `Bgr888` frame is widened whole, on the CPU. Upgrade path: its damage alone, once a
    /// compositor with no 32-bit format and no dma-buf is used at a high rate.
    pub(super) fn rows(&mut self) -> Option<(&[u8], (u32, u32), usize)> {
        let (size, stride) = (self.size(), self.stride as usize);
        let rows = self.pool.canvas(&self.buffer)?;
        if self.format != wl_shm::Format::Bgr888 {
            return Some((rows, size, stride));
        }
        let width = size.0 as usize;
        self.widened.clear();
        for row in rows.chunks_exact(stride) {
            // `Bgr888` is R, G, B in memory.
            self.widened.extend(row[..width * 3].as_chunks::<3>().0.iter().flat_map(|&[r, g, b]| [b, g, r, 255]));
        }
        Some((&self.widened, size, width * 4))
    }

    /// Reverses the landed rows and their `damage` in place: a `y_invert` capture arrives
    /// bottom-up, and every consumer (staging, the desktop unmix) reads top-down.
    pub(super) fn flip_rows(&mut self, damage: &mut [DamageRect]) {
        let (height, stride) = (self.height as usize, self.stride as usize);
        if let Some(canvas) = self.pool.canvas(&self.buffer) {
            flip_rows(canvas, stride, height);
        }
        flip_damage(damage, self.height);
    }
}

fn flip_damage(damage: &mut [DamageRect], height: u32) {
    for d in damage {
        d.y = height.saturating_sub(d.y.saturating_add(d.height));
    }
}

pub(super) fn pixel_bytes(format: wl_shm::Format) -> u32 {
    if format == wl_shm::Format::Bgr888 { 3 } else { 4 }
}

/// The stride of a buffer whose compositor names none, on the 4 bytes GL and wl_shm want.
pub(super) fn stride(width: u32, format: wl_shm::Format) -> u32 {
    width.saturating_mul(pixel_bytes(format)).checked_next_multiple_of(4).unwrap_or(u32::MAX)
}

/// `create_buffer`'s arguments for a compositor-chosen size, `None` for an empty one, a stride
/// narrower than `pixel` bytes per pixel, or anything past the protocol's `i32`, pool size included.
fn buffer_layout(width: u32, height: u32, stride: u32, pixel: u32) -> Option<(i32, i32, i32, usize)> {
    let len = i32::try_from(u64::from(stride) * u64::from(height))
        .ok()
        .filter(|&len| len > 0 && width > 0 && u64::from(stride) >= u64::from(width) * u64::from(pixel))?;
    Some((i32::try_from(width).ok()?, i32::try_from(height).ok()?, i32::try_from(stride).ok()?, len as usize))
}

fn flip_rows(canvas: &mut [u8], stride: usize, height: usize) {
    let rows = &mut canvas[..stride * height];
    for y in 0..height / 2 {
        let (top, bottom) = rows.split_at_mut((height - 1 - y) * stride);
        top[y * stride..][..stride].swap_with_slice(&mut bottom[..stride]);
    }
}

/// The shm formats read here, best first: two wl_shm-mandatory ones, then the only one a GLES renderer on
/// NVIDIA offers a capture.
pub(super) fn pick_format(candidates: &[wl_shm::Format]) -> Option<wl_shm::Format> {
    [wl_shm::Format::Xrgb8888, wl_shm::Format::Argb8888, wl_shm::Format::Bgr888]
        .into_iter()
        .find(|preferred| candidates.contains(preferred))
}

/// One `ShmFormat` event's contribution to a negotiation batch: last-event-wins would let a later
/// unsupported format overwrite an earlier supported pick with `None`. Windows prefer ARGB
/// regardless of event order; output capture keeps the first 32-bit format.
pub(super) fn keep_supported(
    current: Option<wl_shm::Format>,
    offered: wl_shm::Format,
    opaque: bool,
) -> Option<wl_shm::Format> {
    if !opaque && offered == wl_shm::Format::Argb8888 {
        return Some(offered);
    }
    current.filter(|&current| current != wl_shm::Format::Bgr888).or_else(|| pick_format(&[offered])).or(current)
}

pub(super) fn negotiate_buffer(
    shm: &smithay_client_toolkit::shm::Shm,
    existing: Option<NegotiatedBuffer>,
    width: u32,
    height: u32,
    stride: u32,
    format: wl_shm::Format,
) -> Option<NegotiatedBuffer> {
    if let Some(buf) = &existing
        && buf.width == width
        && buf.height == height
        && buf.stride == stride
        && buf.format == format
    {
        return existing;
    }
    let (w, h, s, len) = buffer_layout(width, height, stride, pixel_bytes(format))?;
    let mut pool = SlotPool::new(len, shm).ok()?;
    let (buffer, _canvas) = pool.create_buffer(w, h, s, format).ok()?;
    Some(NegotiatedBuffer { pool, buffer, width, height, stride, format, landed: false, widened: Vec::new() })
}

#[cfg(test)]
impl NegotiatedBuffer {
    /// The pool memory, for a test to write what a compositor would.
    pub(super) fn canvas_for_test(&mut self) -> &mut [u8] {
        self.pool.canvas(&self.buffer).expect("a buffer the client never attached")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_layout_refuses_sizes_the_protocol_cannot_carry() {
        assert_eq!(buffer_layout(1920, 1080, 7680, 4), Some((1920, 1080, 7680, 7680 * 1080)));
        assert_eq!(buffer_layout(1920, 1080, 7744, 4), Some((1920, 1080, 7744, 7744 * 1080)), "padded stride");
        let max_exact = (i32::MAX as u32) / 4;
        assert_eq!(
            buffer_layout(max_exact, 1, max_exact * 4, 4),
            Some((max_exact as i32, 1, (max_exact * 4) as i32, (max_exact * 4) as usize)),
        );
        assert_eq!(buffer_layout(1920, 1080, 7679, 4), None, "stride narrower than width * 4");
        assert_eq!(buffer_layout((1 << 30) + 1, 1, 4, 4), None, "width * 4 wraps u32 to stride");
        assert_eq!(buffer_layout(1 << 29, 1, i32::MAX as u32, 4), None, "i32::MAX stride is short for 1 << 29 px");
        assert_eq!(buffer_layout(1 << 30, 1, (1u32 << 30).saturating_mul(4), 4), None, "stride past i32");
        assert_eq!(buffer_layout(1 << 31, 1, u32::MAX, 4), None, "width past i32");
        assert_eq!(buffer_layout(16, 1 << 31, 64, 4), None, "height past i32");
        assert_eq!(buffer_layout(16_384, 1 << 15, 65_536, 4), None, "a pool past i32::MAX bytes");
        // wl_shm_pool.create_buffer answers a zero dimension with a fatal `invalid_stride`.
        for (width, height, stride) in [(0, 0, 0), (0, 10, 64), (16, 0, 64)] {
            assert_eq!(buffer_layout(width, height, stride, 4), None, "{width}x{height}");
        }
    }

    #[test]
    fn keep_supported_never_overwrites_a_supported_format_with_an_unsupported_one() {
        let first = keep_supported(None, wl_shm::Format::Xrgb8888, true);
        assert_eq!(first, Some(wl_shm::Format::Xrgb8888));
        assert_eq!(keep_supported(first, wl_shm::Format::Rgb565, true), Some(wl_shm::Format::Xrgb8888));
        let alpha = keep_supported(first, wl_shm::Format::Argb8888, false);
        assert_eq!(alpha, Some(wl_shm::Format::Argb8888));
        assert_eq!(keep_supported(alpha, wl_shm::Format::Xrgb8888, false), alpha);
        assert_eq!(keep_supported(alpha, wl_shm::Format::Rgb565, false), alpha);
        // An unsupported first format still lets a later supported one through.
        let none = keep_supported(None, wl_shm::Format::Rgb565, true);
        assert_eq!(none, None);
        assert_eq!(keep_supported(none, wl_shm::Format::Argb8888, true), Some(wl_shm::Format::Argb8888));
        // Packed RGB is the last resort, in either order.
        let packed = keep_supported(None, wl_shm::Format::Bgr888, true);
        assert_eq!(packed, Some(wl_shm::Format::Bgr888));
        assert_eq!(keep_supported(packed, wl_shm::Format::Rgb565, true), packed);
        assert_eq!(keep_supported(packed, wl_shm::Format::Xrgb8888, true), first);
        assert_eq!(keep_supported(first, wl_shm::Format::Bgr888, true), first);
    }
}
