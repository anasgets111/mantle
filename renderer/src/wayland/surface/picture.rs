//! The picture under the pointer during a drag out of the shell: one node, painted once.

use wayland_client::protocol::wl_surface::WlSurface;

use super::*;
use crate::layout::scene::NodeId;

/// Names the picture's layers in the painter's per-surface pools; no surface id holds a space.
const PICTURE: &str = "drag picture";

/// The drag's icon surface. Hyprland aborts a drag whose icon goes, so it lives as long as the drag.
pub(in crate::wayland) struct DragPicture {
    bound: Option<BoundSurface>,
    scale: crate::wayland::scale::SurfaceScale,
    pub(in crate::wayland) surface: WlSurface,
    /// The point of the node under the pointer.
    grabbed: crate::geometry::LogicalPoint,
}

impl DragPicture {
    /// Puts the grabbed point under the pointer, in a commit of its own: Hyprland's `attach` resets the
    /// offset, and smithay forgets one sent before it took the drag.
    pub(in crate::wayland) fn place(&self) {
        // ponytail: below wl_surface v5 the picture hangs from the pointer by its corner.
        if self.surface.version() >= 5 {
            self.surface.offset(-self.grabbed.x.round() as i32, -self.grabbed.y.round() as i32);
            self.surface.commit();
        }
    }
}

impl App {
    pub(in crate::wayland) fn create_drag_picture(&self, grabbed: crate::geometry::LogicalPoint) -> DragPicture {
        let surface = self.compositor_state.create_surface(&self.queue_handle);
        DragPicture { bound: None, scale: self.surface_scale(&surface, &self.queue_handle), surface, grabbed }
    }

    /// Paints node `id` of surface `index` as it looks now, cut to its box and
    /// without its own or an ancestor's transform.
    pub(in crate::wayland) fn paint_drag_picture(
        &mut self,
        picture: &mut DragPicture,
        index: usize,
        id: NodeId,
    ) -> Result<(), String> {
        let source = &self.surfaces[index];
        let tree = self.client.scene().surface(&source.surface_id);
        let path = tree.and_then(|tree| layout::scene::path_to_node(tree, id)).ok_or("its node is gone")?;
        let node = path.last().ok_or("its node is gone")?.alone();
        let logical = (node.rect.width.ceil() as u32, node.rect.height.ceil() as u32);
        if logical.0 == 0 || logical.1 == 0 {
            return Err("its node is empty".into());
        }
        let (width, height) = source.scale.physical_size(logical);
        let scale = source.scale.factor_120() as f32 / 120.0;
        let list = layout::paint::build_with_control(&node, scale, &[], None, &self.shaping);

        if !picture.scale.fractional() && picture.surface.version() >= 3 {
            picture.surface.set_buffer_scale(source.scale.buffer_scale());
        }
        picture.scale.set_destination(logical);

        let (Some(egl), Some(painter)) = (self.egl.as_ref(), self.text_painter.as_mut()) else {
            return Err("nothing was painted yet".into());
        };
        let native_window =
            WlEglSurface::new(picture.surface.id(), width as i32, height as i32).map_err(|err| err.to_string())?;
        // SAFETY: `native_window` is the live `wl_egl_window` just built, and `BoundSurface` keeps it
        // until `release_window` destroyed the EGL surface.
        let egl_surface = unsafe { egl.create_window_surface(native_window.ptr() as *mut c_void) }?;
        picture.bound = Some(BoundSurface { egl_surface, native_window, size: (width, height) });
        egl.make_current(Some(egl_surface), Some(egl.context)).map_err(|err| err.to_string())?;
        self.current_egl_surface = Some(egl_surface);
        // A refused drag never shows its icon, and a blocking swap would wait for that.
        egl.swap_interval(0)?;

        painter.resize(width, height);
        painter.sync();
        let whole = PhysicalRect { x0: 0, y0: 0, x1: width as i32, y1: height as i32 };
        let shaders = self.gl.as_ref().map(|gl| layout::paint::Shaders { gl, stage: &mut self.shader_stage });
        let _ = layout::paint::execute(
            PICTURE,
            painter,
            &mut self.image_cache,
            &mut self.capture_cache,
            &list,
            scale,
            (width as f32, height as f32),
            &[whole],
            shaders,
        );
        // Cache-wide flags: left set, the next surface painted would take them for its own (ADR-0185).
        let _ = (self.image_cache.take_deferred(), self.image_cache.take_refused());
        use khronos_egl::api::EGL1_0;
        // SAFETY: `egl_surface` was made current on `egl.display` above.
        egl::egl_result(unsafe { khronos_egl::Static.eglSwapBuffers(egl.display.as_ptr(), egl_surface.as_ptr()) })?;
        picture.place();
        Ok(())
    }

    pub(in crate::wayland) fn release_drag_picture(&mut self, mut picture: DragPicture) {
        if let Some(bound) = picture.bound.take() {
            self.release_window(PICTURE, bound);
        }
        picture.scale.destroy();
        picture.surface.destroy();
    }
}
