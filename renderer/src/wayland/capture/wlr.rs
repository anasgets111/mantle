//! wlr-screencopy: one frame object per request, negotiated at `BufferDone`.

use wayland_client::protocol::wl_output::Transform;
use wayland_client::{Dispatch, WEnum};

use super::shm::{negotiate_buffer, pick_format, pixel_bytes};
use super::*;
use crate::image::capture::quarter_turn;

/// wlr-screencopy's `Buffer` event, checked before it is trusted: an unsupported format would
/// silently corrupt colours, and a stride narrower than its rows would read past them, as would one off the
/// 4 bytes GL counts rows in. Packed RGB is widened first, so any stride will do.
fn wlr_buffer_valid(format: wl_shm::Format, width: u32, stride: u32) -> bool {
    let least = width.saturating_mul(pixel_bytes(format));
    pick_format(&[format]).is_some() && stride >= least && (stride.is_multiple_of(4) || pixel_bytes(format) == 3)
}

/// The transform a wlr buffer still carries, given its output's and its upright extent: the
/// region as the compositor clips it to the output, else the output's logical size. wlr-screencopy
/// names none and compositors disagree: Hyprland sends upright buffers, niri and Pinnacle native
/// ones, which a quarter turn shows as a crossed shape.
/// ponytail: 180, the plain flips and extents under 1 px off square keep their shape and stay
/// `Normal`, so they draw as sent on niri and Pinnacle. Upgrade path: ext, which names the
/// transform per frame.
fn wlr_transform(
    output: Transform,
    (width, height): (u32, u32),
    region: Option<LogicalRect>,
    logical: Option<(f32, f32)>,
) -> Transform {
    let (up_width, up_height) = match (region, logical) {
        (Some(region), Some(logical)) => {
            let clipped = crop_fraction(region, logical);
            (clipped.width * logical.0, clipped.height * logical.1)
        }
        (Some(region), None) => (region.width, region.height),
        (None, Some(logical)) => logical,
        (None, None) => return Transform::Normal,
    };
    // Under 1 px off square is square: a square region comes back from its clip with f32 noise.
    let upright = up_width - up_height;
    let crossed = upright.abs() >= 1.0 && (width as f32 - height as f32) * upright < 0.0;
    if crossed && quarter_turn(output) { output } else { Transform::Normal }
}

impl App {
    /// [`wlr_transform`] for `id`'s landing frame, `None` for an output no longer known.
    fn landing_wlr_transform(&self, id: &NodeId) -> Option<Transform> {
        let source = self.captures.sources.get(id)?;
        let (Some(Proto::Wlr(wlr)), CaptureTarget::Output(name)) = (&source.proto, &source.target) else { return None };
        let buffer = if wlr.dmabuf_active {
            source.dmabuf_state.shape().map(|shape| (shape.width, shape.height))
        } else {
            wlr.buffer.as_ref().map(|buffer| (buffer.width, buffer.height))
        }?;
        let info = self.output_state.info(&self.wl_output_named(name)?)?;
        let logical = info.logical_size.map(|(width, height)| (width as f32, height as f32));
        Some(wlr_transform(info.transform, buffer, source.region, logical))
    }
}

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, NodeId> for App {
    fn event(
        state: &mut Self,
        proxy: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        id: &NodeId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::Event;
        let source = state.captures.sources.get_mut(id).filter(|source| source.owns(proxy));
        let Some(CaptureSource { proto: Some(Proto::Wlr(wlr)), captured, live, .. }) = source else { return };
        // The compositor answers `copy_with_damage` once the output changes since its last frame for this
        // client, which may be never: only a live source that has its picture can wait.
        // ponytail: wlroots keeps that damage per output, so of two live captures of one, the second can stay
        // a change behind until the next. Upgrade path: take it back and `copy` when the first lands.
        let copy = if *captured && live.is_some() {
            zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1::copy_with_damage
        } else {
            zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1::copy
        };
        match event {
            Event::Buffer { format: WEnum::Value(format), width, height, stride } => {
                let valid = wlr_buffer_valid(format, width, stride);
                wlr.negotiating = valid.then_some((width, height, stride, format));
            }
            Event::LinuxDmabuf { format, width, height } => {
                wlr.dmabuf_format = Some((width, height, format));
            }
            Event::BufferDone => {
                let shm_negotiating = wlr.negotiating.take();
                let dmabuf_offer = wlr.dmabuf_format.take();
                let qh = state.queue_handle.clone();
                let used_dmabuf = dmabuf_offer.is_some_and(|(width, height, fourcc)| {
                    let cached = state.captures.sources.get(id).and_then(|s| s.dmabuf_state.shape());
                    let unchanged = cached.is_some_and(|shape| {
                        shape.width == width && shape.height == height && shape.format.fourcc == fourcc
                    });
                    if unchanged {
                        state.captures.ensure_dmabuf_back(&qh, *id)
                    } else {
                        // wlr-screencopy names one fourcc with no modifier list (unlike ext's
                        // `dmabuf_format`): trust EGL's own importable set for it instead, the
                        // same "or EGL's own" allowance amendment decision 1 makes for a device.
                        state.captures.ensure_probed(state.egl.as_ref());
                        let offered: Vec<FormatModifier> =
                            match (state.captures.dmabuf_probe.support(), state.egl.as_ref()) {
                                (Some(support), Some(egl)) => support.importable_modifiers(egl, fourcc),
                                _ => Vec::new(),
                            };
                        let offer = DmabufOffer { id: *id, width, height, offered: &offered };
                        state.captures.negotiate_dmabuf(state.egl.as_ref(), &qh, offer)
                    }
                });

                if used_dmabuf {
                    let Some(source) = state.captures.sources.get_mut(id) else { return };
                    if let Some(Proto::Wlr(wlr)) = source.proto.as_mut() {
                        wlr.dmabuf_active = true;
                    }
                    let Some(buffer) = source.dmabuf.back() else {
                        fail_source(&mut state.captures, id);
                        return;
                    };
                    copy(proxy, buffer.wl_buffer());
                    return;
                }

                let Some(CaptureSource { proto: Some(Proto::Wlr(wlr)), .. }) = state.captures.sources.get_mut(id)
                else {
                    return;
                };
                wlr.dmabuf_active = false;
                // No usable shm offer fails the source: retrying would get the same offer back.
                // ponytail: this includes a frame copied through shm while its dma-buf allocation
                // awaits `created`, failing a dma-buf-only source for good. Hyprland, niri and
                // Pinnacle all offer shm; the upgrade is to skip the frame and re-request it on
                // the answer, as ext does.
                let Some((width, height, stride, format)) = shm_negotiating else {
                    fail_source(&mut state.captures, id);
                    return;
                };
                let existing = wlr.buffer.take();
                wlr.buffer = negotiate_buffer(&state.shm, existing, width, height, stride, format);
                let Some(negotiated) = wlr.buffer.as_ref() else {
                    fail_source(&mut state.captures, id);
                    return;
                };
                copy(proxy, negotiated.buffer.wl_buffer());
            }
            Event::Flags { flags } => {
                wlr.y_invert = matches!(flags, WEnum::Value(f) if f.contains(zwlr_screencopy_frame_v1::Flags::YInvert));
            }
            Event::Ready { .. } => {
                proxy.destroy();
                // ponytail: a y-inverted dma-buf copy stays flipped; compositors that set it are expected to offer shm too.
                if wlr.y_invert
                    && !wlr.dmabuf_active
                    && let Some(buffer) = wlr.buffer.as_mut()
                {
                    buffer.flip_rows();
                }
                // After the row flip: the transform turns the buffer as its rows now run.
                let transform = state.landing_wlr_transform(id).unwrap_or(Transform::Normal);
                state.capture_cache.set_transform(*id, transform);
                land_ready_frame(&mut state.captures, &mut state.capture_cache, id);
                state.request_next_if_live(*id);
            }
            Event::Failed => {
                fail_frame(&mut state.captures, id);
            }
            // `Damage` is not this buffer's: wlroots names the output's, whatever the region, and only what
            // changed since the last frame of any capture of that output. Each frame is read whole.
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{ID, Wire, XRGB, id};
    use super::*;

    // Frame events: `buffer` 0, `flags` 1, `ready` 2, `failed` 3, `damage` 4, `linux_dmabuf` 5,
    // `buffer_done` 6; requests: `copy` 0, `destroy` 1, `copy_with_damage` 2. Manager: `capture_output` 0,
    // `capture_output_region` 1.

    fn frame(w: &mut Wire) -> u32 {
        id(w.wlr().frame.as_ref())
    }

    fn shm_buffer(w: &mut Wire) -> u32 {
        id(w.wlr().buffer.as_ref().map(|negotiated| negotiated.buffer.wl_buffer()))
    }

    /// A frame copies into the shm buffer its `buffer` event sized, lands upright whichever way
    /// its rows came, and the next frame copies into the same buffer.
    #[test]
    fn a_frame_copies_through_shm_lands_upright_and_reuses_its_buffer() {
        for y_invert in [false, true] {
            let mut w = Wire::new(Protocol::Wlr, Some(f32::INFINITY));
            let manager = id(w.app.captures.backend.wlr.as_ref());
            let f = frame(&mut w);
            assert_eq!(w.requests(manager), [(0, f)]);
            w.send(f, 0, &[XRGB, 1, 3, 4]);
            w.send(f, 6, &[]);
            let b = shm_buffer(&mut w);
            assert_eq!(w.requests(f), [(0, b)], "an idle output has no damage to wait for");
            let rows = [1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3];
            w.wlr().buffer.as_mut().unwrap().canvas_for_test()[..12].copy_from_slice(&rows);
            w.send(f, 1, &[u32::from(y_invert)]);
            w.send(f, 2, &[0, 0, 0]);
            assert_eq!(w.requests(f).last(), Some(&(1, 0)), "the landed frame is destroyed");
            let landed = w.wlr().buffer.as_mut().unwrap().rows().unwrap().0[..12].to_vec();
            let upright = if y_invert { [3, 3, 3, 3, 2, 2, 2, 2, 1, 1, 1, 1] } else { rows };
            assert_eq!(landed, upright, "y_invert {y_invert}");
            assert_eq!(w.app.capture_cache.poll(), [ID]);
            assert!(w.source().captured);

            w.read();
            let next = frame(&mut w);
            assert_eq!(w.requests(manager), [(0, f), (0, next)], "an uncapped source asks again");
            w.send(next, 0, &[XRGB, 1, 3, 4]);
            w.send(next, 6, &[]);
            assert_eq!(w.requests(next), [(2, b)], "the negotiated buffer is reused, once something changed");
        }
    }

    /// wlroots names the output's damage, not the region's, and one capture's frame uses up another's.
    #[test]
    fn a_landed_frame_is_read_whole_whatever_damage_it_names() {
        let mut w = Wire::new(Protocol::Wlr, Some(f32::INFINITY));
        let f = frame(&mut w);
        w.send(f, 0, &[XRGB, 2, 2, 8]);
        w.send(f, 6, &[]);
        w.send(f, 4, &[500, 500, 1, 1]);
        w.send(f, 2, &[0, 0, 0]);
        assert_eq!(w.source().unread, Some(vec![]));
    }

    /// The compositor crops when asked, so a `region` that moved needs a new frame, a still's too and also
    /// when it moved while a frame was out: a live one, waiting for damage, is taken back. The new frame waits
    /// for no damage: the output may be idle.
    #[test]
    fn a_region_that_moves_is_captured_again_at_once() {
        for (live, in_flight) in [("false", false), ("false", true), ("true", false), ("true", true)] {
            let label = format!("live {live}, in flight {in_flight}");
            let mut w = Wire::over(&format!(
                r#"region = state("region", {{ x = 0, y = 0, width = 8, height = 8 }})
                return panel {{ id = "bar", layer = "top", output = "TEST", width = 100, height = 32,
                    child = capture {{ output = "TEST", live = {live}, region = region, width = 8, height = 8 }} }}"#
            ));
            let manager = id(w.app.captures.backend.wlr.as_ref());
            let paint = |w: &mut Wire| {
                w.app.captures.sources.values_mut().for_each(|source| source.unread = None);
                w.app.painted_for_test(0);
                w.app.sync_captures();
                w.settle();
            };
            let land = |w: &mut Wire| {
                let f = frame(w);
                w.send(f, 0, &[XRGB, 1, 1, 4]);
                w.send(f, 6, &[]);
                w.send(f, 2, &[0, 0, 0]);
                f
            };
            paint(&mut w);
            w.node = *w.app.captures.sources.keys().next().unwrap();
            let taken_back = live == "true" && in_flight;
            if !in_flight || taken_back {
                land(&mut w);
            }
            if taken_back {
                paint(&mut w);
            }
            let out = w.requests(manager).len();
            w.app.client.lua().load("region:set({ x = 9, y = 0, width = 8, height = 8 })").exec().unwrap();
            assert!(w.app.client.re_resolve_if_dirty());
            paint(&mut w);
            if in_flight {
                assert_eq!(w.requests(manager).len(), out, "{label}: one at a time");
                if taken_back {
                    let source = w.source_mut();
                    source.last_request = source.last_request.map(|last| last - RESIZE_AFTER);
                    w.app.request_due_captures();
                    w.settle();
                } else {
                    land(&mut w);
                }
                paint(&mut w);
            }
            assert_eq!(w.requests(manager).len(), out + 1, "{label}");
            let second = land(&mut w);
            assert_eq!(w.requests(second)[0].0, 0, "{label}: `copy`");
            paint(&mut w);
            assert_eq!(w.requests(manager).len(), out + if live == "true" { 2 } else { 1 }, "{label}: once");
        }
    }

    /// Gives the source a `width` x `height` region and the mock's output `transform`.
    fn turn(w: &mut Wire, transform: Transform, (width, height): (f32, f32)) -> LogicalRect {
        let region = LogicalRect { x: 0.0, y: 0.0, width, height };
        w.source_mut().region = Some(region);
        let wl_output = id(w.app.wl_output_named("TEST").as_ref());
        // `geometry` 0 (x, y, mm, mm, subpixel, make "", model "", transform), then `done` 2.
        w.send(wl_output, 0, &[0, 0, 0, 0, 0, 1, 0, 1, 0, transform as u32]);
        w.send(wl_output, 2, &[]);
        region
    }

    /// A wlr buffer carries its output's transform only when its shape is the upright extent's
    /// turned (niri, Pinnacle); Hyprland's upright buffer and every non-quarter turn stay `Normal`.
    #[test]
    fn a_wlr_frame_takes_its_output_transform_only_when_its_shape_shows_it() {
        // (output transform, buffer width and height, region width and height, landed transform)
        let cases = [
            (Transform::Normal, (3, 1), (10.0, 30.0), Transform::Normal),
            (Transform::_90, (3, 1), (10.0, 11.0), Transform::_90),
            (Transform::_270, (1, 3), (30.0, 10.0), Transform::_270),
            (Transform::Flipped270, (3, 1), (10.0, 30.0), Transform::Flipped270),
            (Transform::_90, (1, 3), (10.0, 30.0), Transform::Normal),
            (Transform::_90, (2, 2), (10.0, 30.0), Transform::Normal),
            (Transform::_90, (1, 3), (20.0, 20.0), Transform::Normal),
            (Transform::_180, (3, 1), (10.0, 30.0), Transform::Normal),
        ];
        for (output, (width, height), (region_width, region_height), landed) in cases {
            let mut w = Wire::new(Protocol::Wlr, Some(f32::INFINITY));
            let region = turn(&mut w, output, (region_width, region_height));
            let f = frame(&mut w);
            w.send(f, 0, &[XRGB, width, height, width * 4]);
            w.send(f, 6, &[]);
            w.send(f, 2, &[0, 0, 0]);
            assert_eq!(w.app.capture_cache.transform(ID), landed, "{output:?} {width}x{height} in {region:?}");
        }
        // The mock sends no logical size. With one, a region clips to it: this landscape region
        // overhangs a portrait output's right edge, so Hyprland's upright buffer is portrait.
        let (portrait, overhang) =
            (Some((1080.0, 1920.0)), LogicalRect { x: 1000.0, y: 0.0, width: 300.0, height: 200.0 });
        assert_eq!(wlr_transform(Transform::_90, (80, 200), Some(overhang), portrait), Transform::Normal);
        assert_eq!(wlr_transform(Transform::_90, (1920, 1080), None, portrait), Transform::_90, "no region");
        let clipped_landscape = LogicalRect { x: 780.0, y: 0.0, width: 400.0, height: 200.0 };
        assert_eq!(wlr_transform(Transform::_90, (200, 300), Some(clipped_landscape), portrait), Transform::_90);
        // A square region comes back from its clip with f32 noise; a buffer 1 px off square from
        // scale rounding is still square.
        let square = LogicalRect { x: 1.0, y: 1.0, width: 300.0, height: 300.0 };
        assert_eq!(wlr_transform(Transform::_90, (301, 300), Some(square), portrait), Transform::Normal, "near square");
    }

    /// A `region` may be any width, so packed RGB rows may end off 4 bytes; 32-bit ones never do.
    #[test]
    fn a_stride_must_hold_its_rows_and_only_packed_rgb_may_leave_it_unaligned() {
        let [packed, xrgb] = [wl_shm::Format::Bgr888, wl_shm::Format::Xrgb8888];
        for (format, stride, valid) in [
            (packed, 9, true),
            (packed, 12, true),
            (packed, 8, false),
            (xrgb, 12, true),
            (xrgb, 13, false),
            (xrgb, 8, false),
        ] {
            assert_eq!(wlr_buffer_valid(format, 3, stride), valid, "{format:?} {stride}");
        }
    }

    /// No usable shm offer at `buffer_done` fails the source, as `failed` does.
    #[test]
    fn a_frame_without_a_usable_shm_offer_fails_the_source() {
        let unread = wl_shm::Format::Rgb565 as u32;
        let offers: [&[[u32; 4]]; 3] = [&[], &[[XRGB, 4, 2, 8]], &[[unread, 4, 2, 16]]];
        for buffers in offers {
            let mut w = Wire::new(Protocol::Wlr, Some(f32::INFINITY));
            let f = frame(&mut w);
            for args in buffers {
                w.send(f, 0, args);
            }
            w.send(f, 6, &[]);
            assert_eq!(w.requests(f), [(1, 0)], "{buffers:?}: destroyed, nothing copied");
            assert!(w.source().failed && !w.source().in_flight, "{buffers:?}");
        }
        let mut w = Wire::new(Protocol::Wlr, Some(f32::INFINITY));
        let f = frame(&mut w);
        w.send(f, 3, &[]);
        assert_eq!(w.requests(f), [(1, 0)]);
        assert!(w.source().failed && !w.source().in_flight, "`failed` pauses the source");
    }

    /// A frame copies into the dma-buf back slot only once the compositor has created it, and only
    /// for the exact shape it was allocated for; anything else copies through shm (this process
    /// has no dma-buf support to renegotiate with), and only a dma-buf frame awaits an import.
    #[test]
    fn a_frame_uses_the_created_dmabuf_slot_only_for_its_exact_shape() {
        const XR24: u32 = 0x3432_5258;
        let shape = DmabufShape { width: 4, height: 2, format: FormatModifier { fourcc: XR24, modifier: 0 } };
        // (slot created, `linux_dmabuf` offer, copies into the slot)
        let cases = [
            (true, Some([XR24, 4, 2]), true),
            (true, Some([XR24, 4, 4]), false),
            (true, Some([XR24, 8, 2]), false),
            (true, Some([0x3432_5241, 4, 2]), false),
            (true, None, false),
            (false, Some([XR24, 4, 2]), false),
        ];
        for (created, linux_dmabuf, into_slot) in cases {
            let label = format!("created {created}, offer {linux_dmabuf:?}");
            let mut w = Wire::new(Protocol::Wlr, None);
            let params = w.pending_slot(shape);
            if created {
                // `created` is event 0; 0xff00_0000 is the first server-allocated id.
                w.send(params.id().protocol_id(), 0, &[0xff00_0000]);
            }
            // A `_90` output with a portrait region: the 4x2 buffer, in either slot, turns.
            turn(&mut w, Transform::_90, (10.0, 30.0));
            let f = frame(&mut w);
            if let Some(args) = linux_dmabuf {
                w.send(f, 5, &args);
            }
            w.send(f, 0, &[XRGB, 4, 2, 16]);
            w.send(f, 6, &[]);
            let into = if into_slot { 0xff00_0000 } else { shm_buffer(&mut w) };
            assert_eq!(w.requests(f), [(0, into)], "{label}");
            assert_eq!(w.wlr().dmabuf_active, into_slot, "{label}");
            w.send(f, 2, &[0, 0, 0]);
            assert_eq!(!w.source().shm, into_slot, "{label}");
            assert!(w.source().captured && !w.source().in_flight, "{label}");
            assert_eq!(w.app.capture_cache.transform(ID), Transform::_90, "{label}");
        }
    }

    /// A screen turned off fails every frame, and wlroots sends no output event when it is back: a live
    /// capture asks again a second later, no sooner however often the panel repaints, until one lands.
    #[test]
    fn a_failed_live_frame_is_asked_for_again_a_second_later() {
        let mut w = Wire::over(
            r#"return panel { id = "bar", layer = "top", output = "TEST", width = 100, height = 32,
                child = capture { output = "TEST", live = true, width = 8, height = 8 } }"#,
        );
        w.app.captures.backend.ext = None;
        w.app.painted_for_test(0);
        w.app.sync_captures();
        w.settle();
        let manager = id(w.app.captures.backend.wlr.as_ref());
        let node = *w.app.captures.sources.keys().next().unwrap();
        for asked in 1..4 {
            let (_, f) = *w.requests(manager).last().unwrap();
            assert_eq!(w.requests(manager).len(), asked);
            w.send(f, 3, &[]);
            for _ in 0..50 {
                w.app.sync_captures();
                w.app.request_due_captures();
            }
            w.settle();
            assert_eq!(w.requests(manager).len(), asked, "not at the live rate");
            let source = w.app.captures.sources.get_mut(&node).unwrap();
            source.last_request = source.last_request.map(|last| last - RETRY_AFTER);
            w.app.request_due_captures();
            w.settle();
        }
        let (_, f) = *w.requests(manager).last().unwrap();
        w.send(f, 0, &[XRGB, 1, 1, 4]);
        w.send(f, 6, &[]);
        w.send(f, 2, &[0, 0, 0]);
        let source = &w.app.captures.sources[&node];
        assert!(source.captured && !source.failed, "back at its own rate");
    }
}
