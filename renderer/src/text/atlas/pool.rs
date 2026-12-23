//! The offscreens a [`TextPainter`] keeps between paints: free scratch targets by size, finished
//! layers, and the unfiltered sources of tweening ones.

use femtovg::{ImageFlags, ImageId, ImageInfo, PixelFormat};
use glow::HasContext;
use rustc_hash::FxHashMap as HashMap;

use super::TextPainter;
use crate::geometry::PhysicalRect;
use crate::layout::paint::{Draw, DrawCmd};

/// Distinct offscreen sizes [`TextPainter`] keeps between paints (ADR-0217).
const SCRATCH_SIZES: usize = 16;
/// The bytes those pooled offscreens may hold between paints, as [`LAYER_BYTES`] caps layers.
const SCRATCH_BYTES: usize = 64 << 20;

/// Paints, by any surface, a finished layer outlives the last paint of its own surface's list that
/// held it, and the bytes all of them may hold, least recently held first (ADR-0258). The age
/// is a fallback for a surface whose layers [`TextPainter::release_surface`] did not free: every
/// paint of a live one sweeps its own. A pooled size its own surface has not asked for in more than
/// as many of its paints is deleted too.
pub(crate) const LAYER_PAINTS: u64 = 1000;
pub(crate) const LAYER_BYTES: usize = 64 << 20;

/// A layer's shadows, one image per layer it casts, and content, finished on one surface for the
/// command that drew them, whether every kept image is safe to sample off texel centres (exact size,
/// edge-padded slack, or a cleared slack beside a transparent edge), the content's used size, and the
/// paint that last held it.
pub(super) type KeptLayer = (String, DrawCmd, (Vec<ImageId>, ImageId), bool, (usize, usize), u64);

/// A kept layer as [`TextPainter::layer`] answers it: its images, clamped flag and used size.
type Kept = ((Vec<ImageId>, ImageId), bool, (usize, usize));

/// An unfiltered layer subtree kept across frames while its `effect.blur` or `effect.tone` tweens,
/// so the blur reads the cached raster instead of repainting and flushing every frame (#198).
pub(super) type KeptSource = (String, PhysicalRect, Vec<DrawCmd>, ImageId, u64);

/// A pooled offscreen's owner and allocated size. Owned, so a released surface frees its own and no
/// other's: sizes alone cannot tell a gone full-screen lock from the live full-screen wallpaper.
pub(super) type PoolKey = (String, (usize, usize));

/// A pooled size's free images, with the paint that last asked for it and its own surface's paint
/// count then.
pub(super) type Pooled<T> = (u64, u64, Vec<T>);

/// The sizes to delete to bring a scratch pool back to [`SCRATCH_SIZES`] and [`SCRATCH_BYTES`]:
/// those asked for longest ago, never one the paint `now` asked for (ADR-0262). Then any size its
/// own surface has not asked for in more than [`LAYER_PAINTS`] of the paints counted in `painted`,
/// such as the targets a one-off rebuild returned (#201). Pure so the policy is testable without
/// the GL context `delete_image` needs.
/// ponytail: one paint's own sizes stay past either ceiling, so a surface of many glasses at sigma
/// 32 or more can hold more until its next paint asks for fewer. An idle surface keeps its orphans
/// until it paints again; upgrade path: a wall-clock grace period.
fn stalest<T>(scratch: &HashMap<PoolKey, Pooled<T>>, now: u64, painted: &HashMap<String, u64>) -> Vec<PoolKey> {
    let mut by_age: Vec<_> = scratch.iter().map(|(key, (asked, ..))| (*asked, key)).collect();
    by_age.sort_unstable();
    let mut bytes: usize = scratch.iter().map(|((_, (w, h)), (.., free))| w * h * 4 * free.len()).sum();
    let mut sizes = scratch.len();
    let mut evicted = Vec::new();
    for (asked, key) in by_age {
        if (sizes <= SCRATCH_SIZES && bytes <= SCRATCH_BYTES) || asked == now {
            break;
        }
        sizes -= 1;
        bytes -= (key.1).0 * (key.1).1 * 4 * scratch[key].2.len();
        evicted.push(key.clone());
    }
    for (key, (_, mine, _)) in scratch {
        let idle = painted.get(&key.0).map_or(0, |own| own.saturating_sub(*mine));
        if idle > LAYER_PAINTS && !evicted.contains(key) {
            evicted.push(key.clone());
        }
    }
    evicted
}

impl TextPainter {
    /// An offscreen allocated at `size`, reused from the pool when one is free. The caller clears
    /// it: a reused target still holds the last paint's pixels.
    pub fn take_scratch(&mut self, surface: &str, size: (usize, usize)) -> Option<ImageId> {
        let stamps = self.coming(surface);
        let (asked, mine, free) = self.scratch.get_mut(&(surface.to_owned(), size))?;
        let image = free.pop()?;
        // Asked for on this paint, though `keep_layer` may keep what it took and never return it, so
        // the spares stay. An emptied size keeps its old stamps and ages out.
        if !free.is_empty() {
            (*asked, *mine) = stamps;
        }
        Some(image)
    }

    /// The stamps of `surface`'s coming [`Self::recycle_scratch`] tick.
    fn coming(&self, surface: &str) -> (u64, u64) {
        (self.paints + 1, self.painted.get(surface).copied().unwrap_or(0) + 1)
    }

    /// Returns a dead offscreen to the pool mid-frame so later layers in the same paint reuse it.
    /// Stamped for the coming [`Self::recycle_scratch`] tick so `stalest` treats it as active on
    /// this paint.
    pub fn return_scratch(&mut self, surface: &str, id: ImageId, size: (usize, usize)) {
        let (now, mine) = self.coming(surface);
        let entry = self.scratch.entry((surface.to_owned(), size)).or_insert((now, mine, Vec::new()));
        (entry.0, entry.1) = (now, mine);
        entry.2.push(id);
    }

    /// What `command` last finished into on `surface`, whether every image in it is safe to sample
    /// off texel centres, and the content's used size.
    pub fn layer(&self, surface: &str, command: &DrawCmd) -> Option<Kept> {
        self.layers
            .iter()
            .find(|(on, kept, ..)| on == surface && kept.same_layer(command))
            .map(|(_, _, images, clamped, used, _)| (images.clone(), *clamped, *used))
    }

    /// Keeps `images` for `command`, answering the images of one it replaces for the pool.
    pub fn keep_layer(
        &mut self,
        surface: &str,
        command: &DrawCmd,
        images: (Vec<ImageId>, ImageId),
        clamped: bool,
        used: (usize, usize),
    ) -> Vec<(ImageId, (usize, usize))> {
        let old = self.layers.iter().position(|(on, kept, ..)| on == surface && kept.same_layer(command));
        let old = old.map(|at| self.layers.swap_remove(at));
        self.layers.push((surface.to_owned(), command.clone(), images, clamped, used, self.paints));
        self.pooled(old.into_iter().flat_map(|(.., (casts, content), _, _, _)| casts.into_iter().chain([content])))
    }

    /// A cached unfiltered raster for `commands` at `clip` on `surface`, refreshed for this paint.
    pub fn layer_source(&mut self, surface: &str, clip: PhysicalRect, commands: &[DrawCmd]) -> Option<ImageId> {
        let paints = self.paints;
        let entry = self
            .sources
            .iter_mut()
            .find(|(on, at, kept, ..)| on == surface && *at == clip && kept.as_slice() == commands)?;
        entry.4 = paints;
        Some(entry.3)
    }

    /// Whether `surface`'s last paint drew `command` too, noting it for the next paint otherwise.
    pub fn repeated_box(&mut self, surface: &str, command: &DrawCmd) -> bool {
        let (_, now) = self.coming(surface);
        self.drawn_boxes.retain(|(on, _, at)| on != surface || at + 1 >= now);
        let last =
            |(on, drawn, at): &(String, DrawCmd, u64)| on == surface && at + 1 == now && drawn.same_layer(command);
        if self.drawn_boxes.iter().any(last) {
            return true;
        }
        self.drawn_boxes.push((surface.to_owned(), command.clone(), now));
        false
    }

    /// Whether a layer with `commands` was just retired on this paint (its filter parameters moved).
    pub fn layer_tweening(&self, commands: &[DrawCmd]) -> bool {
        self.retired_layers.iter().any(|retired| retired.as_slice() == commands)
    }

    /// Keeps `image` as the unfiltered source for `commands` at `clip`, answering any replaced
    /// image for the pool.
    pub fn keep_source(
        &mut self,
        surface: &str,
        clip: PhysicalRect,
        commands: &[DrawCmd],
        image: ImageId,
    ) -> Option<(ImageId, (usize, usize))> {
        let old = self
            .sources
            .iter()
            .position(|(on, _, kept, ..)| on == surface && kept.as_slice() == commands)
            .map(|at| self.sources.swap_remove(at).3);
        self.sources.push((surface.to_owned(), clip, commands.to_vec(), image, self.paints));
        old.map(|id| (id, self.canvas.image_size(id).unwrap_or_default()))
    }

    /// Drops `surface`'s layers its list no longer `holds`, and any cached unfiltered sources whose
    /// layer is no longer changing, answering their images so this paint can reuse them immediately.
    pub fn prune_surface_layers(
        &mut self,
        surface: &str,
        holds: impl Fn(&DrawCmd) -> bool,
    ) -> Vec<(ImageId, (usize, usize))> {
        self.retired_layers.clear();
        let mut retired_ids = Vec::new();
        let paints = self.paints;
        let gone = self.layers.extract_if(.., |(on, kept, .., held)| {
            let ours = on == surface;
            let stays = !ours || holds(kept);
            if ours && stays {
                *held = paints;
            }
            !stays
        });
        for (_, kept, (casts, content), ..) in gone {
            retired_ids.extend(casts.into_iter().chain([content]));
            if let Draw::Layer { shader: None, silhouette: false, commands, .. } = kept.draw {
                self.retired_layers.push(commands);
            }
        }
        // After the layers: a source outlives only the layer that just retired.
        let gone = self.sources.extract_if(.., |(on, _, commands, ..)| {
            on == surface && !self.retired_layers.iter().any(|retired| retired == commands)
        });
        retired_ids.extend(gone.map(|(_, _, _, id, _)| id));
        self.pooled(retired_ids.into_iter())
    }

    /// Enforces [`LAYER_PAINTS`] and [`LAYER_BYTES`] across kept layers and tweening sources after
    /// a paint, answering evicted images for the pool.
    pub fn trim_layers(&mut self, surface: &str) -> Vec<(ImageId, (usize, usize))> {
        self.retired_layers.clear();
        self.layers.sort_unstable_by_key(|(.., held)| std::cmp::Reverse(*held));
        self.sources.sort_unstable_by_key(|(.., held)| std::cmp::Reverse(*held));
        let (paints, mut bytes) = (self.paints, 0);
        let (kept, retired): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.layers).into_iter().partition(|(on, _, images, _, _, held)| {
                let live = if on == surface { *held == paints } else { paints - held <= LAYER_PAINTS };
                let size = self.layer_bytes(images);
                live && bytes + size <= LAYER_BYTES && {
                    bytes += size;
                    true
                }
            });
        self.layers = kept;
        let (kept_sources, retired_sources): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.sources).into_iter().partition(|(on, _, _, id, held)| {
                let live = if on == surface { *held == paints } else { paints - held <= LAYER_PAINTS };
                let size = self.image_bytes(*id);
                live && bytes + size <= LAYER_BYTES && {
                    bytes += size;
                    true
                }
            });
        self.sources = kept_sources;
        self.pooled(
            retired
                .into_iter()
                .flat_map(|(.., (casts, content), _, _, _)| casts.into_iter().chain([content]))
                .chain(retired_sources.into_iter().map(|(_, _, _, id, _)| id)),
        )
    }

    fn image_bytes(&self, id: ImageId) -> usize {
        self.canvas.image_size(id).map_or(0, |(w, h)| w * h * 4)
    }

    /// What a layer's images hold, at the sizes they are allocated at.
    fn layer_bytes(&self, (casts, content): &(Vec<ImageId>, ImageId)) -> usize {
        casts.iter().chain([content]).map(|&id| self.image_bytes(id)).sum()
    }

    /// `images` with the sizes they are allocated at, which the pool keys by (ADR-0370).
    fn pooled(&self, images: impl Iterator<Item = ImageId>) -> Vec<(ImageId, (usize, usize))> {
        images.map(|id| (id, self.canvas.image_size(id).unwrap_or_default())).collect()
    }

    /// Allocates render targets without uploading zero pixels from the CPU. On NVIDIA that
    /// upload can cost milliseconds at each texture's first framebuffer attachment.
    pub fn allocate_scratch(&mut self, (width, height): (usize, usize)) -> Option<ImageId> {
        let (w, h) = (i32::try_from(width).ok()?, i32::try_from(height).ok()?);
        let gl = &self.gl;
        // SAFETY: the painter's context is current. Restore bindings and clear state before
        // returning to femtovg, whose queued commands have yet to run.
        let texture = unsafe {
            let framebuffer = gl.create_framebuffer().ok()?;
            let Ok(texture) = gl.create_texture() else {
                gl.delete_framebuffer(framebuffer);
                return None;
            };
            let bound_texture = gl.get_parameter_texture(glow::TEXTURE_BINDING_2D);
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            gl.tex_storage_2d(glow::TEXTURE_2D, 1, glow::RGBA8, w, h);
            for param in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, param, glow::LINEAR as i32);
            }
            for param in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, param, glow::CLAMP_TO_EDGE as i32);
            }
            gl.bind_texture(glow::TEXTURE_2D, bound_texture);

            let bound_framebuffer = gl.get_parameter_framebuffer(glow::DRAW_FRAMEBUFFER_BINDING);
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(framebuffer));
            gl.framebuffer_texture_2d(
                glow::DRAW_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(texture),
                0,
            );
            let complete = gl.check_framebuffer_status(glow::DRAW_FRAMEBUFFER) == glow::FRAMEBUFFER_COMPLETE;
            if complete {
                let scissor = gl.is_enabled(glow::SCISSOR_TEST);
                let [r, g, b, a] = gl.get_parameter_bool_array(glow::COLOR_WRITEMASK);
                gl.disable(glow::SCISSOR_TEST);
                gl.color_mask(true, true, true, true);
                gl.clear_buffer_f32_slice(glow::COLOR, 0, &[0.0; 4]);
                gl.color_mask(r, g, b, a);
                if scissor {
                    gl.enable(glow::SCISSOR_TEST);
                }
            }
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, bound_framebuffer);
            if !complete {
                gl.delete_framebuffer(framebuffer);
                gl.delete_texture(texture);
                return None;
            }
            (texture, framebuffer)
        };
        let flags = ImageFlags::PREMULTIPLIED | ImageFlags::FLIP_Y;
        let info = ImageInfo::new(flags, width, height, PixelFormat::Rgba8);
        let Ok(id) = self.canvas.create_image_from_native_texture(texture.0, info) else {
            // SAFETY: allocation succeeded in the current context and registration failed.
            unsafe {
                gl.delete_framebuffer(texture.1);
                gl.delete_texture(texture.0);
            }
            return None;
        };
        self.scratch_textures.insert(id, texture);
        Some(id)
    }

    /// The framebuffer `id`'s texture is attached to, when `id` is a scratch target.
    pub fn scratch_framebuffer(&self, id: ImageId) -> Option<glow::Framebuffer> {
        self.scratch_textures.get(&id).map(|(_, framebuffer)| *framebuffer)
    }

    pub(super) fn delete_scratch(&mut self, id: ImageId) {
        self.canvas.delete_image(id);
        if let Some((texture, framebuffer)) = self.scratch_textures.remove(&id) {
            // SAFETY: the painter's context is current and femtovg dropped its framebuffer.
            unsafe {
                self.gl.delete_framebuffer(framebuffer);
                self.gl.delete_texture(texture);
            }
        }
    }

    /// Returns one paint's offscreens to the pool and deletes the sizes [`stalest`] picks.
    pub fn recycle_scratch(&mut self, surface: &str, used: impl IntoIterator<Item = (ImageId, (usize, usize))>) {
        for (id, size) in used {
            self.return_scratch(surface, id, size);
        }
        let (now, mine) = self.coming(surface);
        self.paints = now;
        self.painted.insert(surface.to_owned(), mine);
        for key in stalest(&self.scratch, now, &self.painted) {
            for id in self.scratch.remove(&key).into_iter().flat_map(|(.., free)| free) {
                self.delete_scratch(id);
            }
        }
    }

    /// What the offscreen pool and the kept layers hold, as `(pool images, pool bytes, layers,
    /// layer bytes)`, for `wayland::memory_profile`. Both are GPU images the driver may mirror in
    /// host memory, which `malloc` counts and `image` does not.
    pub fn census(&self) -> (usize, usize, usize, usize) {
        let pooled = self.scratch.iter().map(|((_, (w, h)), (.., free))| (free.len(), free.len() * w * h * 4));
        let (images, pool_bytes) = pooled.fold((0, 0), |(n, bytes), (more, extra)| (n + more, bytes + extra));
        let layer_bytes = self.layers.iter().map(|(_, _, images, ..)| self.layer_bytes(images)).sum::<usize>()
            + self.sources.iter().map(|(_, _, _, id, _)| self.image_bytes(*id)).sum::<usize>();
        (images, pool_bytes, self.layers.len() + self.sources.len(), layer_bytes)
    }

    /// Deletes `surface`'s finished layers and pooled offscreens. A gone surface never paints again
    /// to sweep its own, and an idle shell paints too little for [`LAYER_PAINTS`] to age them: a
    /// full-screen lock with a blur held 50 MiB after unlock. The GL context must be current.
    pub fn release_surface(&mut self, surface: &str) {
        let layers = self.layers.extract_if(.., |(on, ..)| on == surface);
        let layers = layers.flat_map(|(_, _, (casts, content), ..)| casts.into_iter().chain([content]));
        let sources = self.sources.extract_if(.., |(on, ..)| on == surface).map(|(_, _, _, id, _)| id);
        let gone: Vec<_> = layers.chain(sources).collect();
        self.painted.remove(surface);
        self.drawn_boxes.retain(|(on, ..)| on != surface);
        for id in gone {
            self.delete_scratch(id);
        }
        self.release_pool(surface);
    }

    /// Deletes `surface`'s pooled offscreens alone: its finished layers can differ by two colour steps
    /// from drawing them again (ADR-0427). The GL context must be current.
    pub fn release_pool(&mut self, surface: &str) {
        let owned: Vec<_> = self.scratch.keys().filter(|(on, _)| on == surface).cloned().collect();
        for key in owned {
            for id in self.scratch.remove(&key).into_iter().flat_map(|(.., free)| free) {
                self.delete_scratch(id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clip_tweening_its_width_does_not_keep_every_size_it_passed_through() {
        // Each frame of the tween is a size nothing will ask for again. Without a cap the pool
        // holds one target per pixel of travel for the rest of the session.
        let pool = |sizes: std::ops::Range<usize>| {
            sizes.map(|n| ((String::new(), (n, 40)), (n as u64, 0, Vec::<()>::new()))).collect::<HashMap<_, _>>()
        };
        let now = 100;
        assert!(
            stalest(&pool(0..SCRATCH_SIZES), now, &HashMap::default()).is_empty(),
            "a pool at capacity deletes nothing"
        );

        let evicted = stalest(&pool(0..SCRATCH_SIZES + 3), now, &HashMap::default());
        assert_eq!(evicted.len(), 3, "only the overflow goes");
        assert_eq!(
            evicted.iter().map(|k| k.1).collect::<Vec<_>>(),
            vec![(0, 40), (1, 40), (2, 40)],
            "asked for longest ago, not largest or newest"
        );
    }

    #[test]
    fn a_pool_over_its_bytes_deletes_the_stalest_sizes_first() {
        let free = |count: usize| vec![(); count];
        // 3440x1440 is 19.8 MB: four pooled is 79 MB, over the 64 MiB cap.
        let pool = HashMap::from_iter([
            ((String::new(), (3440, 1440)), (1, 0, free(2))),
            ((String::new(), (1720, 720)), (2, 0, free(1))),
            ((String::new(), (3440, 1441)), (3, 0, free(2))),
            ((String::new(), (8, 8)), (4, 0, free(1))),
        ]);
        assert_eq!(
            stalest(&pool, 4, &HashMap::default()),
            [(String::new(), (3440, 1440))],
            "the oldest alone brings it under"
        );
        assert!(
            stalest(&pool, 1, &HashMap::default()).is_empty(),
            "the current paint's size stays, over the cap or not"
        );
    }
}
