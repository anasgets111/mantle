//! Reads each landed frame into the picture a paint draws: the frame averaged to the size it is shown at,
//! so a preview is as sharp as its pixels allow and holds one full-size buffer, not two and a texture.

use glow::HasContext;

use super::*;
use crate::image::capture::{covering, empty_image, shown_size, upload_plan};
use crate::layout::paint::DisplayList;
use crate::layout::paint::shader::{ShaderStage, Shrink};
use crate::wayland::dmabuf;

/// Reads what landed for `list`'s captures, and what is shown at a new size, before `execute` draws them.
/// The canvas's GL context must be current (ADR-0039). Never reads a buffer the compositor may be writing.
pub(in crate::wayland) fn read_landed(
    captures: &mut CaptureRegistry,
    cache: &mut CaptureCache,
    egl: Option<&EglState>,
    (gl, stage): (&glow::Context, &mut ShaderStage),
    canvas: &mut femtovg::Canvas<femtovg::renderer::OpenGl>,
    list: &DisplayList,
) {
    captures.free(egl, gl, canvas);
    if captures.sources.is_empty() {
        return;
    }
    let CaptureRegistry { sources, dmabuf_probe, scratch, pending_free, .. } = captures;
    let mut passes = Vec::new();
    let mut read = Vec::new();
    for (id, rect, fit, matrix) in list.capture_boxes() {
        let Some(source) = sources.get_mut(&id).filter(|source| source.desktop.is_none()) else { continue };
        let buffer = match &mut source.proto {
            Some(Proto::Ext(ext)) => ext.buffer.as_mut(),
            Some(Proto::Wlr(wlr)) => wlr.buffer.as_mut(),
            None => None,
        };
        let buffer = buffer.filter(|buffer| source.shm && buffer.landed);
        let full = match &buffer {
            Some(buffer) => Some(buffer.size()),
            None if source.shm => None,
            None => source.dmabuf.front().map(|front| (front.shape().width, front.shape().height)),
        };
        let Some(full) = full else {
            // Gone with its session before a paint came: a `live = false` source still owes its picture.
            source.captured &= source.unread.take().is_none();
            continue;
        };
        // SAFETY: the caller's context is current, and `canvas` draws in it.
        let shrinks = unsafe { stage.shrink(gl, canvas, &[]) };
        let shown = || shown_size(rect, full, cache.crop(id), fit, cache.transform(id), matrix);
        let size = if shrinks { shown() } else { full };
        let owned = source.shm || size != full;
        let fits = cache.holds(id, full, size, owned);
        if source.in_flight && (source.shm || source.dmabuf.reuse) {
            source.resized = !fits;
            continue;
        }
        let damage = match source.unread.take() {
            Some(damage) if fits => damage,
            None if fits => continue,
            _ => Vec::new(),
        };
        let opaque = source.target.is_output();
        let whole = DamageRect::full(full.0, full.1);
        let (parts, froms): (Vec<_>, Vec<_>) =
            upload_plan(&damage, whole).into_iter().map(|rect| covering(rect, full, size)).unzip();
        if let Some(buffer) = buffer {
            let alpha = !opaque && buffer.has_alpha();
            let Some(to) = cache.picture(canvas, id, full, size) else { continue };
            let from = if size == full { Some(to) } else { scratch_image(canvas, scratch, full) };
            if let Some(from) = from
                && let Ok(texture) = canvas.get_native_texture(from)
                && let Some((rows, stride)) = buffer.rows()
            {
                // SAFETY: the caller's context is current; `froms` lie within `rows` and the texture.
                unsafe { upload(gl, texture, rows, stride, &froms, alpha) };
                if from != to {
                    // At once: the next source uploads over it.
                    // SAFETY: as for the first `shrink`.
                    unsafe { stage.shrink(gl, canvas, &[Shrink { from, size: full, to, to_size: size, parts }]) };
                }
            }
            if matches!(source.dmabuf_state, DmabufState::Failed) {
                pending_free.extend(source.dmabuf.take_textures());
                source.dmabuf = DmabufSwapchain::default();
            }
            continue;
        }
        let (Some(egl), DmabufProbe::Supported(support)) = (egl, &*dmabuf_probe) else { continue };
        let Some(front) = source.dmabuf.front_mut() else { continue };
        let imported = dmabuf::import(support, egl, gl, canvas, front, opaque);
        let Some(from) = imported.and_then(|()| front.image()) else {
            source.fail_dmabuf("failed to import a dma-buf texture");
            // Nothing was shown, so a `live = false` source still owes its picture.
            source.captured = false;
            continue;
        };
        if size == full {
            source.dmabuf.reuse = false;
            cache.install(id, from, full, full, false);
            continue;
        }
        let Some(to) = cache.picture(canvas, id, full, size) else { continue };
        passes.push(Shrink { from, size: full, to, to_size: size, parts });
        if !source.in_flight {
            read.push(id);
        }
    }
    // SAFETY: as for the first `shrink`.
    if passes.is_empty() || !unsafe { stage.shrink(gl, canvas, &passes) } {
        return;
    }
    let fence = egl.and_then(|egl| Fence::new(egl, gl)).map(Rc::new);
    for id in read {
        let Some(source) = sources.get_mut(&id) else { continue };
        pending_free.extend(source.dmabuf.keep_front());
        source.fence = fence.clone();
    }
}

/// The shared upload texture, at least `size`.
fn scratch_image(
    canvas: &mut femtovg::Canvas<femtovg::renderer::OpenGl>,
    scratch: &mut Option<ImageId>,
    size: (u32, u32),
) -> Option<ImageId> {
    let have = scratch.and_then(|image| canvas.image_size(image).ok()).unwrap_or_default();
    if have.0 < size.0 as usize || have.1 < size.1 as usize {
        scratch.take().into_iter().for_each(|image| canvas.delete_image(image));
        *scratch = empty_image(canvas, (size.0.max(have.0 as u32), size.1.max(have.1 as u32)));
    }
    *scratch
}

/// Uploads `rects` of BGRX `rows` where they lie, straight from the buffer, and leaves GL's unpack state as
/// femtovg does.
///
/// # Safety
///
/// `texture` is a live texture of the current context, and every rect lies within it and `rows`, whose
/// `stride` is a multiple of 4.
unsafe fn upload(
    gl: &glow::Context,
    texture: glow::Texture,
    rows: &[u8],
    stride: usize,
    rects: &[DamageRect],
    alpha: bool,
) {
    let target = glow::TEXTURE_2D;
    // SAFETY: caller's contract.
    unsafe {
        gl.bind_texture(target, Some(texture));
        gl.tex_parameter_i32(target, glow::TEXTURE_SWIZZLE_R, glow::BLUE as i32);
        gl.tex_parameter_i32(target, glow::TEXTURE_SWIZZLE_B, glow::RED as i32);
        gl.tex_parameter_i32(target, glow::TEXTURE_SWIZZLE_A, if alpha { glow::ALPHA } else { glow::ONE } as i32);
        gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, (stride / 4) as i32);
        for rect in rects {
            let (x, y, width, height) = (rect.x as i32, rect.y as i32, rect.width as i32, rect.height as i32);
            let pixels = glow::PixelUnpackData::Slice(Some(&rows[rect.y as usize * stride + rect.x as usize * 4..]));
            gl.tex_sub_image_2d(target, 0, x, y, width, height, glow::RGBA, glow::UNSIGNED_BYTE, pixels);
        }
        gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
        gl.bind_texture(target, None);
    }
}

impl CaptureRegistry {
    /// Whether no source uploads through [`Self::scratch`] any more.
    fn spare_scratch(&self) -> bool {
        self.scratch.is_some() && !self.sources.values().any(|source| source.shm && source.desktop.is_none())
    }

    fn free(
        &mut self,
        egl: Option<&EglState>,
        gl: &glow::Context,
        canvas: &mut femtovg::Canvas<femtovg::renderer::OpenGl>,
    ) {
        if let Some(egl) = egl {
            for freed in self.pending_free.drain(..) {
                dmabuf::free_texture(egl, gl, canvas, freed);
            }
        }
        if self.spare_scratch() {
            self.scratch.take().into_iter().for_each(|image| canvas.delete_image(image));
        }
    }
}

impl App {
    /// Frees what ended captures left now rather than at the next paint, which may be long after.
    pub(super) fn free_captures(&mut self) {
        let captures = &self.captures;
        if captures.pending_free.is_empty() && !self.capture_cache.owes_free() && !captures.spare_scratch() {
            return;
        }
        let (Some(egl), Some(gl), Some(painter)) = (&self.egl, &self.gl, &mut self.text_painter) else { return };
        // The surface that was current may be the one just destroyed.
        if self.current_egl_surface.is_none() && egl.make_current(None, Some(egl.context)).is_err() {
            return;
        }
        self.captures.free(Some(egl), gl, painter.canvas_mut());
        self.capture_cache.upload_landed(painter.canvas_mut());
        // SAFETY: the context is current. No swap follows to submit the deletes.
        unsafe { gl.flush() };
    }
}

#[cfg(test)]
mod tests {
    use femtovg::ImageId;
    use glow::HasContext;
    use wayland_client::protocol::wl_shm;

    use super::super::tests::{Wire, XRGB, id};
    use super::super::*;
    use crate::layout::paint::{Draw, DrawCmd, test_gl, test_painter};

    /// A panel previewing the mock's output at `size` px, its first frame requested, and the GL it paints with.
    struct Preview {
        w: Wire,
        gl: glow::Context,
        stage: crate::layout::paint::shader::ShaderStage,
        painter: crate::wayland::TextPainter,
        node: NodeId,
        _egl: khronos_egl::Instance<khronos_egl::Static>,
    }

    impl Preview {
        fn new(size: u32, live: &str) -> Self {
            let (_egl, painter) = test_painter(8, 8).expect("the picture needs headless EGL");
            let mut w = Wire::over(&format!(
                r#"return panel {{ id = "bar", layer = "top", output = "TEST", width = 100, height = 32,
                    child = capture {{ output = "TEST", live = {live}, width = {size}, height = {size} }} }}"#
            ));
            w.app.painted_for_test(0);
            w.app.sync_captures();
            w.settle();
            let node = *w.app.captures.sources.keys().next().unwrap();
            Preview { gl: test_gl(&_egl), stage: Default::default(), w, painter, node, _egl }
        }

        fn ext(&self) -> &ExtProto {
            match &self.w.app.captures.sources[&self.node].proto {
                Some(Proto::Ext(ext)) => ext,
                _ => panic!("not an ext source"),
            }
        }

        fn frame(&self) -> u32 {
            id(self.ext().frame.as_ref())
        }

        fn offer(&mut self, size: u32, format: u32) {
            let session = id(self.ext().session.as_ref());
            self.w.send(session, 0, &[size, size]);
            self.w.send(session, 1, &[format]);
            self.w.send(session, 4, &[]);
        }

        /// Writes `pixel(x, y)` (B, G, R, X) over the whole buffer, then `ready` with `damage`.
        fn land(&mut self, damage: Option<[u32; 4]>, pixel: impl Fn(u32, u32) -> [u8; 4]) {
            let frame = self.frame();
            let Some(Proto::Ext(ext)) = &mut self.w.app.captures.sources.get_mut(&self.node).unwrap().proto else {
                unreachable!()
            };
            let buffer = ext.buffer.as_mut().unwrap();
            let width = buffer.width;
            for (i, out) in buffer.canvas_for_test().as_chunks_mut::<4>().0.iter_mut().enumerate() {
                *out = pixel(i as u32 % width, i as u32 / width);
            }
            if let Some(damage) = damage {
                self.w.send(frame, 1, &damage);
            }
            self.w.send(frame, 3, &[]);
        }

        /// What a repaint of the panel does to its captures.
        fn paint(&mut self) {
            self.read();
            self.w.app.sync_captures();
            self.w.settle();
        }

        fn read(&mut self) {
            let app = &mut self.w.app;
            let list = app.surfaces[0].last_painted.as_ref().unwrap().1.clone();
            let gl = (&self.gl, &mut self.stage);
            read_landed(&mut app.captures, &mut app.capture_cache, None, gl, self.painter.canvas_mut(), &list);
            app.capture_cache.upload_landed(self.painter.canvas_mut());
        }

        /// The GL state a read touches, which femtovg does not set for itself.
        fn gl_state(&self) -> Vec<i32> {
            let names = [
                glow::UNPACK_ROW_LENGTH,
                glow::UNPACK_ALIGNMENT,
                glow::FRAMEBUFFER_BINDING,
                glow::TEXTURE_BINDING_2D,
                glow::ACTIVE_TEXTURE,
                glow::SCISSOR_TEST,
                glow::BLEND,
            ];
            // SAFETY: the test's context is current.
            let mut state: Vec<i32> = names.map(|name| unsafe { self.gl.get_parameter_i32(name) }).to_vec();
            let mut viewport = [0; 4];
            // SAFETY: as above.
            unsafe { self.gl.get_parameter_i32_slice(glow::VIEWPORT, &mut viewport) };
            state.extend(viewport);
            state
        }

        fn resize(&mut self, size: f32) {
            fn walk(commands: &mut [DrawCmd], size: f32) {
                for command in commands {
                    match &mut command.draw {
                        Draw::Capture { .. } => (command.rect.width, command.rect.height) = (size, size),
                        Draw::Clipped { commands, .. } | Draw::Transformed { commands, .. } => walk(commands, size),
                        _ => {}
                    }
                }
            }
            walk(&mut self.w.app.surfaces[0].last_painted.as_mut().unwrap().1.commands, size);
        }

        fn image(&self) -> ImageId {
            self.w.app.capture_cache.get(self.node).expect("a picture").0
        }

        /// The picture as its texture stores it, before any swizzle, four bytes each.
        fn picture(&mut self) -> ((usize, usize), Vec<[u8; 4]>) {
            let image = self.image();
            let canvas = self.painter.canvas_mut();
            let (width, height) = canvas.image_size(image).unwrap();
            let texture = canvas.get_native_texture(image).unwrap();
            let mut bytes = vec![0; width * height * 4];
            // SAFETY: the test's context is current and `bytes` holds the whole texture.
            unsafe {
                let framebuffer = self.gl.create_framebuffer().unwrap();
                self.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
                let (target, slot) = (glow::TEXTURE_2D, glow::COLOR_ATTACHMENT0);
                self.gl.framebuffer_texture_2d(glow::FRAMEBUFFER, slot, target, Some(texture), 0);
                let into = glow::PixelPackData::Slice(Some(&mut bytes));
                self.gl.read_pixels(0, 0, width as i32, height as i32, glow::RGBA, glow::UNSIGNED_BYTE, into);
                self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                self.gl.delete_framebuffer(framebuffer);
            }
            ((width, height), bytes.as_chunks::<4>().0.to_vec())
        }

        fn frames(&self) -> usize {
            self.w.requests(id(self.ext().session.as_ref())).len()
        }
    }

    /// One-pixel columns, black and white: every downscale but an average of all of them shows stripes.
    fn stripes(x: u32, _: u32) -> [u8; 4] {
        if x.is_multiple_of(2) { [0; 4] } else { [255; 4] }
    }

    fn grey(pixel: &[u8; 4]) -> bool {
        pixel[..3].iter().all(|c| c.abs_diff(127) <= 2) && pixel[3] == 255
    }

    /// A frame is averaged to the size it is shown at, its buffer goes back only once a paint read it, and
    /// the next frame's damage alone is read again.
    #[test]
    fn a_frame_becomes_a_picture_at_its_shown_size_before_the_next_is_asked_for() {
        let mut p = Preview::new(8, "true");
        p.offer(64, XRGB);
        p.land(None, stripes);
        assert_eq!(p.frames(), 1, "the frame just landed is unread, and its buffer is the only one");
        // As a flush leaves it.
        // SAFETY: the test's context is current.
        unsafe { p.gl.enable(glow::BLEND) };
        let state = p.gl_state();
        p.paint();
        assert_eq!(p.gl_state(), state);
        let (size, pixels) = p.picture();
        assert_eq!(size, (8, 8));
        assert!(pixels.iter().all(grey), "{pixels:?}");
        assert_eq!(p.w.app.capture_cache.get(p.node).map(|(_, w, h)| (w, h)), Some((64, 64)), "`fit` sees the source");
        assert_eq!(p.frames(), 2, "read, so the next frame may use the buffer");

        // Red (BGRX) in the top row's sources; green elsewhere, which no damage names.
        p.land(Some([0, 0, 64, 7]), |_, y| if y < 7 { [0, 0, 255, 0] } else { [0, 255, 0, 0] });
        p.paint();
        let (_, pixels) = p.picture();
        assert!(pixels[..8].iter().all(|p| p[0] > 200 && p[2] == 0 && p[3] == 255), "{pixels:?}");
        assert!(pixels[16..].iter().all(grey), "outside the damage nothing is read: {pixels:?}");
    }

    /// Near full size the whole frame is drawn, its channels in order.
    #[test]
    fn a_capture_shown_near_full_size_keeps_every_pixel() {
        let mut p = Preview::new(28, "true");
        p.offer(32, XRGB);
        p.land(None, |x, _| if x < 16 { [255, 0, 0, 0] } else { [0, 0, 255, 0] });
        p.paint();
        let (size, pixels) = p.picture();
        assert_eq!(size, (32, 32));
        // Kept as the buffer's BGRX; the texture's swizzle puts it in order when it is drawn.
        let halves = |row: &[[u8; 4]]| row[..16] == [[255, 0, 0, 0]; 16] && row[16..] == [[0, 0, 255, 0]; 16];
        assert!(pixels.chunks(32).all(halves), "{pixels:?}");
        let image = p.image();
        let texture = p.painter.canvas_mut().get_native_texture(image).unwrap();
        // SAFETY: the test's context is current.
        let swizzle = unsafe {
            p.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            [glow::TEXTURE_SWIZZLE_R, glow::TEXTURE_SWIZZLE_G, glow::TEXTURE_SWIZZLE_B, glow::TEXTURE_SWIZZLE_A]
                .map(|channel| p.gl.get_tex_parameter_i32(glow::TEXTURE_2D, channel) as u32)
        };
        assert_eq!(swizzle, [glow::BLUE, glow::GREEN, glow::RED, glow::ONE]);
        assert_eq!(p.frames(), 2);
    }

    /// An unchanged source never gives its buffer back, so a preview of one that grows takes it after
    /// [`RESIZE_AFTER`], keeping its picture meanwhile. A frame that lands before then is enough.
    #[test]
    fn a_grown_preview_takes_its_buffer_back_and_never_reads_one_the_compositor_has() {
        let mut p = Preview::new(8, "true");
        p.offer(64, XRGB);
        p.land(None, stripes);
        p.paint();
        let (out, session) = (p.frame(), id(p.ext().session.as_ref()));
        p.resize(16.0);
        p.paint();
        assert_eq!(p.picture().0, (8, 8), "the compositor may be writing the only full-size buffer");
        assert!(!p.w.requests(out).contains(&(0, 0)), "not at once: a changing source is about to answer");
        let source = p.w.app.captures.sources.get_mut(&p.node).unwrap();
        source.last_request = source.last_request.map(|last| last - RESIZE_AFTER);
        let due = p.w.app.captures.next_request_deadline().expect("the loop wakes for it");
        assert!(due <= Instant::now());
        p.w.app.request_due_captures();
        p.w.settle();
        assert_eq!((p.w.requests(out).last(), p.frames()), (Some(&(0, 0)), 2), "its frame goes, and no other is asked");
        p.paint();
        assert_eq!((id(p.ext().session.as_ref()), p.frames()), (session, 3), "read, and lent out again");
        let (size, pixels) = p.picture();
        assert_eq!(size, (16, 16));
        assert!(pixels.iter().all(grey), "{pixels:?}");

        p.resize(32.0);
        p.paint();
        assert!(p.w.app.captures.next_request_deadline().is_some());
        let session = id(p.ext().session.as_ref());
        p.land(Some([0, 0, 4, 4]), stripes);
        p.paint();
        let (size, pixels) = p.picture();
        assert_eq!((size, id(p.ext().session.as_ref())), ((32, 32), session));
        assert!(pixels.iter().all(grey), "a small change at a new size is read whole: {pixels:?}");
        assert_eq!(p.w.app.captures.next_request_deadline(), None, "idle again");
    }

    /// A still keeps its full-size buffer, so it is sharp at any later size without a new capture; the size
    /// may change on every paint.
    #[test]
    fn a_still_is_read_again_at_each_size_it_is_shown_at() {
        let mut p = Preview::new(8, "false");
        p.w.app.sync_captures();
        assert!(!p.w.app.captures.sources[&p.node].deferred, "a repaint asks for no second frame");
        p.offer(64, XRGB);
        p.land(None, stripes);
        for size in [8, 10, 24, 6] {
            p.resize(size as f32);
            p.paint();
            let (shown, pixels) = p.picture();
            assert_eq!(shown, (size, size));
            // 10 and 24 do not divide 64, so an output pixel weighs its edge columns unevenly.
            assert!(pixels.iter().all(|p| p[0].abs_diff(127) <= 48), "{size}: {pixels:?}");
        }
        assert_eq!(p.frames(), 1);
    }

    /// A window keeps its translucency, but only where its format carries alpha; an output has none.
    #[test]
    fn only_a_window_whose_format_has_alpha_keeps_it() {
        let argb = wl_shm::Format::Argb8888 as u32;
        for (window, format, alpha) in [(true, argb, 128), (true, XRGB, 255), (false, argb, 255)] {
            let mut p = Preview::new(8, "true");
            if window {
                p.w.app.captures.sources.get_mut(&p.node).unwrap().target = CaptureTarget::Window("1:a".into());
            }
            p.offer(64, format);
            p.land(None, |_, _| [0, 0, 64, 128]);
            p.read();
            assert!(p.picture().1.iter().all(|pixel| pixel[3] == alpha), "{window} {format}: {:?}", p.picture().1[0]);
        }
    }

    /// A resized source gets a new, empty buffer: until a frame lands there the old picture stays.
    #[test]
    fn a_buffer_with_no_frame_yet_is_never_read() {
        let mut p = Preview::new(8, "true");
        p.offer(64, XRGB);
        p.land(None, stripes);
        p.offer(32, XRGB);
        assert_eq!(p.frames(), 1, "the new size waits for the landed frame's paint");
        p.paint();
        assert!(p.picture().1.iter().all(grey));
        assert_eq!((p.frames(), p.ext().buffer.as_ref().unwrap().width), (2, 32));
        p.resize(16.0);
        p.paint();
        assert_eq!(p.picture().0, (8, 8), "stretched meanwhile, never garbage");
        p.land(None, |_, _| [255; 4]);
        p.paint();
        assert_eq!(p.picture(), ((16, 16), vec![[255; 4]; 256]));
    }

    /// sway's GLES renderer on NVIDIA offers only packed RGB; a compositor offering nothing readable
    /// pauses the source, which says so.
    #[test]
    fn packed_rgb_is_read_and_no_readable_format_pauses_the_source() {
        let mut p = Preview::new(8, "true");
        p.offer(32, wl_shm::Format::Bgr888 as u32);
        let node = p.node;
        let frame = p.frame();
        let Some(Proto::Ext(ext)) = &mut p.w.app.captures.sources.get_mut(&node).unwrap().proto else { unreachable!() };
        let canvas = ext.buffer.as_mut().unwrap().canvas_for_test();
        assert_eq!(canvas.len(), 32 * 32 * 3);
        canvas.as_chunks_mut::<3>().0.fill([200, 100, 50]);
        p.w.send(frame, 3, &[]);
        p.paint();
        let (_, pixels) = p.picture();
        assert!(pixels.iter().all(|p| *p == [200, 100, 50, 255]), "{pixels:?}");

        let mut p = Preview::new(8, "true");
        p.offer(32, wl_shm::Format::Rgb565 as u32);
        let source = &p.w.app.captures.sources[&p.node];
        assert!(source.failed && !source.in_flight);
    }

    /// The picture and the full-size buffer both go: with the lock, and with the surface.
    #[test]
    fn a_dropped_capture_keeps_neither_its_picture_nor_its_buffer() {
        let mut p = Preview::new(8, "true");
        p.offer(64, XRGB);
        p.land(None, stripes);
        p.paint();
        let image = p.image();
        p.w.app.drop_role_object(0);
        assert!(p.w.app.captures.sources.is_empty() && p.w.app.capture_cache.get(p.node).is_none());
        p.w.app.capture_cache.upload_landed(p.painter.canvas_mut());
        assert!(p.painter.canvas_mut().image_size(image).is_err(), "the texture is deleted");
    }
}
