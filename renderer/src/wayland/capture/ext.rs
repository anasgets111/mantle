//! ext-image-copy-capture-v1: a persistent session per source, renegotiated on each `Done`.

use wayland_client::{Dispatch, WEnum};

use super::shm::{keep_supported, negotiate_buffer, stride};
use super::*;

impl Dispatch<ext_image_capture_source_v1::ExtImageCaptureSourceV1, NodeId> for App {
    fn event(
        _: &mut Self,
        _: &ext_image_capture_source_v1::ExtImageCaptureSourceV1,
        _: ext_image_capture_source_v1::Event,
        _: &NodeId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // No events; its `NodeId` user data rules out `delegate_noop!`.
    }
}

impl Dispatch<ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1, NodeId> for App {
    fn event(
        state: &mut Self,
        proxy: &ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        id: &NodeId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event;
        let Some(source) = state.captures.sources.get_mut(id).filter(|source| source.owns(proxy)) else { return };
        let reading = source.reading();
        let CaptureSource { proto: Some(Proto::Ext(ext)), target, .. } = source else { return };
        match event {
            Event::BufferSize { width, height } => {
                let format = ext.negotiating.and_then(|(_, _, format)| format);
                ext.negotiating = Some((width, height, format));
            }
            Event::ShmFormat { format: WEnum::Value(format) } => {
                let (width, height, current) = ext.negotiating.unwrap_or((0, 0, None));
                ext.negotiating = Some((width, height, keep_supported(current, format, target.is_output())));
            }
            Event::ShmFormat { format: WEnum::Unknown(_) } => {}
            Event::DmabufFormat { format, modifiers } => {
                ext.dmabuf_formats.extend(
                    modifiers
                        .as_chunks::<8>()
                        .0
                        .iter()
                        .map(|chunk| FormatModifier { fourcc: format, modifier: u64::from_ne_bytes(*chunk) }),
                );
            }
            Event::Done => {
                let Some((width, height, shm_format)) = ext.negotiating.take() else {
                    return;
                };
                let dmabuf_formats = std::mem::take(&mut ext.dmabuf_formats);
                let offer = DoneOffer { width, height, shm_format, dmabuf_formats };
                // A new size replaces the buffer a frame is out for, or still read from.
                if ext.frame.is_some() || reading {
                    ext.pending_done = Some(offer);
                    source.deferred |= reading;
                    return;
                }
                state.apply_ext_done(*id, offer);
            }
            Event::Stopped => state.captures.stop(*id, &mut state.capture_cache),
            _ => {}
        }
    }
}

impl Dispatch<ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1, NodeId> for App {
    fn event(
        state: &mut Self,
        proxy: &ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        id: &NodeId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_frame_v1::{Event, FailureReason};
        let source = state.captures.sources.get_mut(id).filter(|source| source.owns(proxy));
        let Some(CaptureSource { proto: Some(Proto::Ext(ext)), .. }) = source else { return };
        match event {
            Event::Damage { x, y, width, height } => {
                ext.damage.push(DamageRect {
                    x: x.max(0) as u32,
                    y: y.max(0) as u32,
                    width: width.max(0) as u32,
                    height: height.max(0) as u32,
                });
            }
            Event::Transform { transform: WEnum::Value(transform) } => ext.transform = Some(transform),
            Event::Ready => {
                proxy.destroy();
                let transform = ext.transform.take().unwrap_or(wl_output::Transform::Normal);
                state.capture_cache.set_transform(*id, transform);
                land_ready_frame(&mut state.captures, &mut state.capture_cache, id);
                state.request_next_if_live(*id);
            }
            Event::Failed { reason } => {
                match reason {
                    WEnum::Value(FailureReason::BufferConstraints) => {
                        match constraints_changed(&mut state.captures, id) {
                            Some(offer) => state.apply_ext_done(*id, offer),
                            None => state.request_next_if_live(*id),
                        }
                    }
                    // The session's `Stopped` follows and decides whether the source restarts.
                    WEnum::Value(FailureReason::Stopped) => proxy.destroy(),
                    _ => fail_frame(&mut state.captures, id),
                }
            }
            _ => {}
        }
    }
}

impl App {
    /// Re-issues a frame on an already-negotiated ext session, skipping renegotiation. Attaches
    /// the source's dma-buf back slot when one is active, else the shm buffer (ADR-0248
    /// amendment). A frame already outstanding on this session refuses rather than issuing a
    /// second: the protocol's `duplicate_frame` error.
    pub(super) fn create_ext_frame(
        &mut self,
        id: NodeId,
        session: &ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1,
    ) {
        if self
            .captures
            .sources
            .get(&id)
            .is_some_and(|source| matches!(&source.proto, Some(Proto::Ext(ext)) if ext.frame.is_some()))
        {
            return;
        }
        let qh = self.queue_handle.clone();
        let frame = session.create_frame(&qh, id);
        let has_dmabuf_shape =
            self.captures.sources.get(&id).is_some_and(|source| source.dmabuf_state.shape().is_some());
        let use_dmabuf = has_dmabuf_shape && self.captures.ensure_dmabuf_back(&qh, id);
        let Some(source) = self.captures.sources.get_mut(&id) else {
            frame.destroy();
            return;
        };
        if use_dmabuf {
            let Some(buffer) = source.dmabuf.back() else {
                frame.destroy();
                source.in_flight = false;
                // The params handler requests only for a source that has not failed.
                source.deferred |= source.failed && source.live.is_some() && source.target.is_output();
                return;
            };
            let shape = buffer.shape();
            frame.attach_buffer(buffer.wl_buffer());
            frame.damage_buffer(0, 0, shape.width as i32, shape.height as i32);
            frame.capture();
            source.in_flight = true;
            if let Some(Proto::Ext(ext)) = source.proto.as_mut() {
                ext.frame = Some(frame);
            }
            return;
        }
        let Some(Proto::Ext(ext)) = source.proto.as_mut() else {
            frame.destroy();
            source.in_flight = false;
            return;
        };
        // After a dma-buf failure there is no shm buffer yet; build it from the cached offer.
        if ext.buffer.is_none()
            && let Some((width, height, format)) = ext.shm_negotiated
        {
            ext.buffer = negotiate_buffer(&self.shm, None, width, height, stride(width, format), format);
        }
        let Some(negotiated) = ext.buffer.as_ref() else {
            frame.destroy();
            source.in_flight = false;
            if !std::mem::replace(&mut source.failed, true) {
                let name = source.target.name();
                warn!("capture on `{name}` paused: the compositor offers no dma-buf or shm format it can read");
            }
            return;
        };
        frame.attach_buffer(negotiated.buffer.wl_buffer());
        frame.damage_buffer(0, 0, negotiated.width as i32, negotiated.height as i32);
        frame.capture();
        ext.frame = Some(frame);
        source.in_flight = true;
    }

    /// Negotiates and, if nothing is in flight, requests a frame from one `Done` batch (ADR-0248
    /// amendment decision 1). Called directly for a fresh session's first `Done`, and for one
    /// parked behind a frame once that failed or was read.
    pub(super) fn apply_ext_done(&mut self, id: NodeId, offer: DoneOffer) {
        let DoneOffer { width, height, shm_format, dmabuf_formats } = offer;
        let qh = self.queue_handle.clone();
        let negotiation = DmabufOffer { id, width, height, offered: &dmabuf_formats };
        let used_dmabuf = self.captures.negotiate_dmabuf(self.egl.as_ref(), &qh, negotiation);
        {
            let Some(source) = self.captures.sources.get_mut(&id) else { return };
            let Some(Proto::Ext(ext)) = source.proto.as_mut() else { return };
            // Per batch: a dma-buf-only offer must not leave an older size's shm fallback behind.
            ext.shm_negotiated = shm_format.map(|format| (width, height, format));
            if used_dmabuf {
                ext.buffer = None;
            } else if let Some((width, height, format)) = ext.shm_negotiated {
                let existing = ext.buffer.take();
                ext.buffer = negotiate_buffer(&self.shm, existing, width, height, stride(width, format), format);
            }
        }
        let session = self.captures.sources.get(&id).and_then(|s| match &s.proto {
            Some(Proto::Ext(ext)) => ext.session.clone(),
            _ => None,
        });
        if let Some(session) = session {
            self.create_ext_frame(id, &session);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{ID, Wire, buffer, frame, offer, session};
    use super::*;

    // Frame events: `transform` 0, `damage` 1, `ready` 3, `failed` 4 (`unknown` 0,
    // `buffer_constraints` 1, `stopped` 2); requests: `destroy` 0, `attach_buffer` 1,
    // `damage_buffer` 2, `capture` 3. Session events and requests: `capture::tests::session`.

    /// The first `done` sizes an shm buffer and captures into it; `ready` lands the frame with its
    /// damage and transform, then paces the next: a one-shot stops, an uncapped source asks again
    /// on the same session, a capped one waits for the loop.
    #[test]
    fn a_session_negotiates_shm_and_each_ready_lands_then_paces_the_next() {
        for (live, again) in [(None, false), (Some(f32::INFINITY), true), (Some(0.001), false)] {
            let mut w = Wire::new(Protocol::Ext, live);
            let s = session(&w);
            assert!(w.requests(s).is_empty(), "{live:?}: a fresh session waits for its first `done`");
            offer(&mut w, 4, 2);
            let (f, b) = (frame(&w), buffer(&w));
            let negotiated = w.ext().buffer.as_ref().unwrap();
            assert_eq!((negotiated.width, negotiated.height), (4, 2));
            assert_eq!(w.requests(s), [(0, f)]);
            assert_eq!(w.requests(f), [(1, b), (2, 0), (3, 0)], "attach shm, damage it from 0, capture");

            w.send(f, 1, &[-1_i32 as u32, 1, 3, 1]);
            assert_eq!(w.ext().damage, [DamageRect { x: 0, y: 1, width: 3, height: 1 }], "clamped to the buffer");
            w.send(f, 0, &[wl_output::Transform::_90 as u32]);
            assert_eq!(w.ext().transform, Some(wl_output::Transform::_90));
            w.send(f, 3, &[]);
            assert_eq!(w.requests(f).last(), Some(&(0, 0)), "{live:?}: the landed frame is destroyed");
            assert_eq!(w.app.capture_cache.transform(ID), wl_output::Transform::_90);
            assert!(w.app.capture_cache.poll().contains(&ID), "{live:?}: the frame is staged");
            assert!(w.ext().damage.is_empty() && w.ext().transform.is_none());
            assert_eq!(w.requests(s).len(), 1, "{live:?}: its buffer holds the unread frame");
            w.read();
            let source = w.source();
            assert!(source.captured);
            assert_eq!((source.in_flight, source.deferred), (again, live == Some(0.001)), "{live:?}");
            assert_eq!(w.requests(s).len(), 1 + usize::from(again), "{live:?}");
            if again {
                assert_eq!(w.requests(frame(&w))[0], (1, b), "the next frame reuses the buffer");
            }
        }

        // A capped source waits for the loop, which requests it once the cap allows.
        let mut w = Wire::new(Protocol::Ext, Some(0.001));
        offer(&mut w, 4, 2);
        let s = session(&w);
        w.send(frame(&w), 3, &[]);
        w.read();
        assert_eq!(w.requests(s).len(), 1, "not before its cap");
        w.source_mut().live = Some(f32::INFINITY);
        w.app.request_due_captures();
        w.settle();
        assert_eq!(w.requests(s).len(), 2, "the loop requests a due source");
    }

    /// A `live = false` capture takes a new picture when its source resizes, once the last one is read.
    #[test]
    fn a_still_is_captured_again_when_its_source_resizes() {
        let mut w = Wire::new(Protocol::Ext, None);
        let s = session(&w);
        offer(&mut w, 4, 2);
        w.send(frame(&w), 3, &[]);
        offer(&mut w, 8, 2);
        assert_eq!(w.requests(s).len(), 1, "its first picture is still unread");
        w.read();
        assert_eq!((w.requests(s).len(), w.ext().buffer.as_ref().unwrap().width), (2, 8));
        w.send(frame(&w), 3, &[]);
        w.read();
        assert_eq!(w.requests(s).len(), 2, "and only then");
        offer(&mut w, 16, 2);
        assert_eq!((w.requests(s).len(), w.ext().buffer.as_ref().unwrap().width), (3, 16), "idle, at once");
        assert!(w.source().in_flight, "so no paint reads the buffer meanwhile");
    }

    /// A `done` that arrives with a frame out is applied once that frame lands, or once it fails on
    /// `buffer_constraints`; that failure with nothing parked just asks again, `stopped` leaves the
    /// decision to the session's own `stopped`, and anything else makes a live output wait [`RETRY_AFTER`],
    /// on the same session or, once that stopped too, a new one.
    #[test]
    fn a_done_during_a_frame_waits_for_it_and_failures_renegotiate_wait_or_pause() {
        let mut w = Wire::new(Protocol::Ext, Some(f32::INFINITY));
        let s = session(&w);
        offer(&mut w, 4, 2);
        let (f1, b1) = (frame(&w), buffer(&w));
        offer(&mut w, 8, 2);
        assert_eq!((w.requests(s).len(), buffer(&w)), (1, b1), "parked behind the outstanding frame");
        w.send(f1, 3, &[]);
        w.read();
        let (f2, b2) = (frame(&w), buffer(&w));
        assert_ne!(b2, b1);
        assert_eq!(w.ext().buffer.as_ref().unwrap().width, 8);
        assert_eq!(w.requests(f2)[0], (1, b2), "the landed frame's successor uses the parked offer");

        offer(&mut w, 16, 2);
        w.send(f2, 4, &[1]);
        let f3 = frame(&w);
        assert_ne!(f3, f2);
        assert_eq!(w.ext().buffer.as_ref().unwrap().width, 16, "a resize renegotiates");
        assert!(!w.source().failed);

        w.send(f3, 4, &[1]);
        let f4 = frame(&w);
        assert_ne!(f4, f3);
        assert_eq!(w.requests(f4)[0], (1, buffer(&w)), "nothing parked: the next frame, same buffer");

        w.send(f4, 4, &[2]);
        assert_eq!(w.requests(f4).last(), Some(&(0, 0)));
        assert!(!w.source().failed && w.source().in_flight, "`stopped` waits for the session's word");
        w.send(s, 5, &[]);
        assert_eq!(w.requests(s).last(), Some(&(1, 0)), "the stopped session is destroyed");
        let source = w.source();
        assert!(source.proto.is_none() && !source.in_flight && source.deferred, "a live output retries");

        let mut w = Wire::new(Protocol::Ext, Some(f32::INFINITY));
        let s = session(&w);
        offer(&mut w, 4, 2);
        let f = frame(&w);
        offer(&mut w, 8, 2);
        w.send(f, 4, &[0]);
        assert_eq!(w.requests(f).last(), Some(&(0, 0)));
        assert!(w.source().failed && !w.source().in_flight, "any other failure waits");
        w.app.request_due_captures();
        w.settle();
        assert_eq!(w.requests(s).len(), 1, "the loop does not ask again at once");
        let a_second_later = |w: &mut Wire| {
            let source = w.source_mut();
            source.last_request = source.last_request.map(|last| last - RETRY_AFTER);
            w.app.request_due_captures();
            w.settle();
        };
        a_second_later(&mut w);
        assert_eq!((w.requests(s).len(), w.ext().buffer.as_ref().unwrap().width), (2, 8), "by the parked offer");

        w.send(frame(&w), 4, &[0]);
        w.send(s, 5, &[]);
        w.app.request_due_captures();
        assert!(w.source().proto.is_none(), "a session that stops after its frame failed waits as long");
        a_second_later(&mut w);
        assert_ne!(session(&w), s);
        // Its dma-buf is not allocated yet, and no answer asks for a failed source's frame.
        let shape = DmabufShape { width: 4, height: 2, format: FormatModifier { fourcc: 0, modifier: 0 } };
        let params = w.pending_slot(shape);
        offer(&mut w, 4, 2);
        assert!(w.ext().frame.is_none() && !w.source().in_flight);
        w.send(params.id().protocol_id(), 0, &[0xff00_0000]);
        a_second_later(&mut w);
        w.send(frame(&w), 3, &[]);
        assert!(w.source().captured && !w.source().failed, "back at its own rate");
    }
}
