//! Image cache capacity bound, idle texture budget eviction, and stand-in texture selection
//! (ADR-0123, ADR-0182, ADR-0183).

use std::collections::HashSet;

use femtovg::renderer::OpenGl;
use femtovg::{Canvas, ImageId};

use super::{CACHE_CAPACITY, CacheKey, Entry, ImageCache, ImageRequest, Slot};

impl ImageCache {
    /// Holds idle textures to `budget` bytes from here on (ADR-0182). Called whenever the outputs
    /// change, which is the only thing that changes the answer.
    pub fn set_texture_budget(&mut self, budget: usize) {
        self.texture_budget = budget;
    }

    /// Frees last frame's evictions. `layout::paint::canvas::paint_tree` calls this before walking because
    /// femtovg resolves `ImageId` at `flush`, not `fill_path`; mid-walk deletion unbinds a texture
    /// a recorded command still names, drawing blank.
    pub fn release_evicted(&mut self, canvas: &mut Canvas<OpenGl>) {
        self.begin_paint();
        for id in self.evicted.drain(..) {
            canvas.delete_image(id);
        }
    }

    /// Whether a texture was evicted since the last call, which clears it: the cue for the loop to
    /// hand the freed host bytes back (`wayland::trim`).
    pub fn take_freed(&mut self) -> bool {
        std::mem::take(&mut self.freed)
    }

    /// Marks what is asked for from here as this paint's, which the capacity bound never evicts.
    /// A surface's teardown calls it too, so `trim` treats what that surface last asked for as unasked.
    pub fn begin_paint(&mut self) {
        self.paint_start = self.tick;
    }

    /// Evicts idle textures to [`ImageCache::set_texture_budget`], oldest ask first (ADR-0123). The
    /// early return over-estimates on purpose -- idle bytes never exceed resident -- so an untouched
    /// cache skips the walk and [`victims`] measures the idle half. `pinned` contains the image
    /// requests from mapped surfaces' last display lists, collected by `wayland::App`
    /// after paint. Compute it lazily because list walks matter only when evicting. Icons are not
    /// pinned: lists carry theme names, not paths; an icon costs a few KB and one inline reraster.
    /// Node textures no list draws are freed here too, whatever the budget. Pending decodes no
    /// list names are cancelled the same way, whatever the budget. What a shader sampler holds while
    /// its new file decodes is pinned until that lands (ADR-0430).
    ///
    /// ponytail: so while any node texture exists, every paint walks every painted list. Upgrade:
    /// skip the walk when the lists and the node set are unchanged since the last one.
    pub fn trim<'a>(&mut self, pinned: impl FnOnce() -> Vec<ImageRequest<'a>>) {
        let over = self.resident_bytes > self.texture_budget;
        let pending = self.entries.values().any(Entry::decode_pending);
        // ponytail: retain at most a texture budget of replay scratch. Upload larger deltas in
        // strips if their transient allocation becomes a bottleneck.
        if self.replay_pixels.capacity() * size_of::<[u8; 4]>() > self.texture_budget {
            self.replay_pixels = Vec::new();
        }
        if !over
            && !pending
            && self.replay_pixels.capacity() == 0
            && !self.clocks.values().flatten().any(|own| own.texture.is_some())
        {
            return;
        }
        let mut asked = HashSet::new();
        let pinned = pinned()
            .into_iter()
            .map(|request| {
                let wanted = self.key_for(&request);
                asked.insert(wanted.clone());
                let drawn = if self
                    .entries
                    .get(&wanted)
                    .is_some_and(|entry| matches!(entry.slot, Slot::Ready { .. } | Slot::Failed))
                {
                    wanted
                } else {
                    self.stand_in_key(&wanted).unwrap_or(wanted)
                };
                (request.clock.map(|(node, _)| node), drawn)
            })
            .collect::<Vec<_>>();
        // A decode no mapped surface names is scrolled off, hidden or replaced; one asked since
        // `paint_start` belongs to a surface that has not recorded its list yet (ADR-0185).
        let stale = self
            .entries
            .iter()
            .filter(|(key, entry)| {
                entry.decode_pending() && entry.last_hit <= self.paint_start && !asked.contains(*key)
            })
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        stale.iter().for_each(|key| self.evict(key));
        let held = self.held_while_pending(&asked);
        self.release_undrawn_node_textures(&pinned);
        if self.replay_pixels.capacity() != 0
            && !pinned.iter().any(|(_, key)| {
                self.entries.get(key).is_some_and(|entry| matches!(entry.slot, Slot::Ready { anim: Some(_), .. }))
            })
        {
            self.replay_pixels = Vec::new();
        }
        if !over {
            return;
        }
        let pinned = pinned.into_iter().map(|(_, key)| key).chain(held).collect();
        let candidates = self.entries.iter().filter_map(|(key, entry)| match entry.slot {
            Slot::Ready { bytes, .. } => Some((key, bytes, entry.last_hit)),
            _ => None,
        });
        for key in victims(candidates, self.texture_budget, &pinned) {
            self.evict(&key);
        }
    }

    pub(super) fn stand_in_key(&self, wanted: &CacheKey) -> Option<CacheKey> {
        self.entries
            .iter()
            .filter_map(|(key, entry)| {
                (matches!(entry.slot, Slot::Ready { .. }) && compatible_stand_in(wanted, key)).then_some(key)
            })
            .max_by_key(|key| (u64::from(key.box_px.0) * u64::from(key.box_px.1), key.box_px))
            .cloned()
    }

    /// A ready texture at another physical box while a background decode catches up. Its fitted
    /// rect still uses the new logical box; the caller must not treat it as an exact source hit.
    pub(crate) fn stand_in(&mut self, canvas: &mut Canvas<OpenGl>, request: &ImageRequest) -> Option<ImageId> {
        let wanted = self.key_for(request);
        if self.entries.get(&wanted).is_some_and(|entry| matches!(entry.slot, Slot::Failed)) {
            return None;
        }
        let key = self.stand_in_key(&wanted)?;
        self.tick += 1;
        self.entries.get_mut(&key)?.last_hit = self.tick;
        self.showing(canvas, &key, request.clock)
    }

    /// Evicts before inserting, keeping the map within [`CACHE_CAPACITY`]. Queue textures for
    /// [`ImageCache::release_evicted`]: femtovg frees nothing by `ImageId` until told to, so losing
    /// the id leaks the GPU allocation permanently.
    pub(super) fn insert(&mut self, key: CacheKey, slot: Slot) -> &mut Entry {
        // Its own tick, so an insert that did not come through `image` still orders after every
        // earlier one and `last_hit` never ties. That makes the scan below fall back to insertion
        // order exactly where nothing has been asked for twice.
        self.tick += 1;
        while self.entries.len() >= CACHE_CAPACITY {
            // Least recently *asked for*, not oldest inserted (ADR-0183). This bound is the one
            // eviction path that never sees the pin list, and the oldest insert is typically the
            // wallpaper: put up first and asked for on every frame since, so a picker filling the
            // map evicted the one texture certain to be on screen. `image` bumps `last_hit` on
            // every hit, so whatever a mapped surface drew this frame is the newest thing here.
            //
            // ponytail: a linear scan of at most `CACHE_CAPACITY` entries, on the insert that hits
            // the bound and not on the others. A heap would order it in log time and would have to
            // be reordered on every hit, which is the common case; this is the rarer one.
            //
            // Never one this paint asked for: with more images visible than the cap, evicting them
            // re-decodes every one on each repaint. The map exceeds the cap until they go unused;
            // `trim` still bounds the bytes. Nor one a shader sampler holds: its surface may not
            // have painted for many inserts (ADR-0430).
            let Some(coldest) = self
                .entries
                .iter()
                .filter(|(key, entry)| entry.last_hit <= self.paint_start && !self.holds(key))
                .min_by_key(|(_, entry)| entry.last_hit)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.evict(&coldest);
        }
        self.count_animated(&key.path, &slot, true);
        match &slot {
            Slot::Ready { bytes, .. } => self.resident_bytes += *bytes,
            Slot::Failed => self.failed_total += 1,
            Slot::Pending => {}
        }
        self.entries
            .entry(key)
            .insert_entry(Entry { slot, last_hit: self.tick, text: false, sized: false, gif_completion: None })
            .into_mut()
    }

    /// Drops one entry, queues its texture for [`ImageCache::release_evicted`], and subtracts its
    /// bytes.
    pub(super) fn evict(&mut self, key: &CacheKey) {
        if let Some(entry) = self.entries.remove(key) {
            if !self.entries.keys().any(|other| other.path == key.path) {
                self.versions.forget(&key.path);
            }
            self.count_animated(&key.path, &entry.slot, false);
            // A decode for an evicted slot owes a repaint even if it was cancelled before it ran.
            if entry.decode_pending() {
                self.unwant(key);
                self.cancelled.push(key.path.clone());
            }
            match &entry.slot {
                Slot::Ready { image, bytes, .. } => {
                    self.evicted.extend(*image);
                    self.evicted_total += 1;
                    self.freed = true;
                    self.resident_bytes -= *bytes;
                }
                Slot::Pending | Slot::Failed => {}
            }
        }
    }
}

/// Evictions from `(key, bytes, last_hit)` to bring the *idle* bytes under `budget`: oldest ask
/// first, skip `pinned` path/box pairs, stop at budget or when unpinned candidates end. Pure so the
/// policy is testable without an `ImageId`, which femtovg cannot make outside a canvas.
///
/// Idle, not total: those are the only bytes eviction returns, so charging a pin against the budget
/// would evict every idle entry on the way to a figure the pin alone already exceeds.
fn victims<'a>(
    candidates: impl Iterator<Item = (&'a CacheKey, usize, u64)>,
    budget: usize,
    pinned: &HashSet<CacheKey>,
) -> Vec<CacheKey> {
    let mut idle: Vec<_> = candidates.filter(|(key, _, _)| !pinned.contains(*key)).collect();
    idle.sort_by_key(|(_, _, last_hit)| *last_hit);
    let mut resident: usize = idle.iter().map(|(_, bytes, _)| *bytes).sum();
    let mut out = Vec::new();
    for (key, bytes, _) in idle {
        if resident <= budget {
            break;
        }
        resident -= bytes;
        out.push(key.clone());
    }
    out
}

fn compatible_stand_in(wanted: &CacheKey, candidate: &CacheKey) -> bool {
    if wanted.version != candidate.version
        || wanted.tint != candidate.tint
        || wanted.cropped != candidate.cropped
        || wanted.blur_px != candidate.blur_px
        || wanted.plays != candidate.plays
        || wanted.tiled != candidate.tiled
        || wanted.fit_inside != candidate.fit_inside
        || wanted.font_generation != candidate.font_generation
        || wanted.box_px == candidate.box_px
        // Last: comparing paths costs more than the rest together.
        || wanted.path != candidate.path
    {
        return false;
    }
    if !wanted.cropped {
        return true;
    }
    let ((a, b), (c, d)) = (wanted.box_px, candidate.box_px);
    let (a, b, c, d) = (u128::from(a), u128::from(b), u128::from(c), u128::from(d));
    2 * (a * d).abs_diff(b * c) <= a + b + c + d + 3
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::image::tests::{PIL_2X2_RGBA_PNG, key};
    use crate::image::{FileVersion, Fit, Load, Loaded};

    #[test]
    fn trim_cancels_pending_decodes_no_list_names_and_reports_them() {
        let mut cache = ImageCache::inline();
        let request = |path| crate::image::tests::request(Path::new(path), 8);
        let [shown, gone, fresh] = ["/shown.png", "/gone.png", "/fresh.png"].map(|path| cache.key_for(&request(path)));
        for key in [&shown, &gone] {
            assert!(cache.admit(key));
            cache.insert(key.clone(), Slot::Pending);
        }
        cache.begin_paint();
        assert!(cache.admit(&fresh));
        cache.insert(fresh.clone(), Slot::Pending);

        cache.trim(|| vec![request("/shown.png")]);

        let wanted = cache.pool.wanted.lock().unwrap().clone();
        assert!(wanted.contains(&shown) && wanted.contains(&fresh), "named, or asked this paint: kept");
        assert!(!wanted.contains(&gone), "a worker must skip what no list names");
        assert!(!cache.entries.contains_key(&gone) && cache.entries.contains_key(&shown));
        assert_eq!(cache.poll(), vec![gone.path.clone()], "the cancellation owes its lists a repaint (ADR-0185)");
    }

    #[test]
    fn a_pending_size_can_draw_a_ready_size_until_its_decode_lands() {
        use crate::layout::paint::{init_headless_egl, text_painter};
        use crate::text::shaping::ShapingHandle;

        let Some(instance) = init_headless_egl(64, 64) else { return };
        let shaping = ShapingHandle::spawn();
        let Some(mut painter) = text_painter(&instance, &shaping, 64, 64) else { return };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("picture.png");
        std::fs::write(&path, PIL_2X2_RGBA_PNG).unwrap();
        let mut cache = ImageCache::new();
        if cache.pool.workers == 0 {
            return;
        }
        let small = crate::image::tests::request(&path, 16);
        let large = ImageRequest { box_px: (32, 32), ..small };
        let first = cache.image(painter.canvas_mut(), &small, Load::Inline).unwrap();
        assert!(cache.image(painter.canvas_mut(), &large, Load::Background).is_none());
        assert_eq!(cache.stand_in(painter.canvas_mut(), &large), Some(first));
        assert!(cache.stand_in(painter.canvas_mut(), &ImageRequest { fit: Fit::Cover, ..large }).is_none());
        // A blurred SVG always decodes on a worker: a resize keeps its last raster, blurred alike.
        let svg = dir.path().join("picture.svg");
        std::fs::write(&svg, r#"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="2"/>"#).unwrap();
        let blurred = ImageRequest { path: &svg, blur_px: 2, ..small };
        let first = cache.image(painter.canvas_mut(), &blurred, Load::Inline).unwrap();
        assert_eq!(cache.stand_in(painter.canvas_mut(), &ImageRequest { box_px: (32, 32), ..blurred }), Some(first));
        // `image_status`: the file's own size once decoded; a stand-in is not this size's load.
        assert_eq!(cache.loaded(&small), Some(Loaded::Ready(Some((2, 2)))));
        // Decoded without its size, as a thumbnail hit nobody asked the size of: a `status` asks.
        let small_key = cache.key_for(&small);
        if let Some(Slot::Ready { natural, .. }) = cache.entries.get_mut(&small_key).map(|entry| &mut entry.slot) {
            *natural = None;
        }
        let sized = ImageRequest { wants_size: true, ..small };
        let deadline = Instant::now() + Duration::from_secs(5);
        while cache.loaded(&sized) != Some(Loaded::Ready(Some((2, 2)))) {
            assert!(Instant::now() < deadline, "the header read never landed");
            cache.poll();
            std::thread::yield_now();
        }
        assert_eq!(cache.loaded(&large), None);
        let missing = dir.path().join("missing.png");
        let gone = ImageRequest { path: &missing, ..small };
        assert!(cache.image(painter.canvas_mut(), &gone, Load::Inline).is_none());
        assert_eq!(cache.loaded(&gone), Some(Loaded::Failed));
    }

    /// ADR-0430. A sampler decodes on a worker: the asking draw gets nothing, as does a draw of a
    /// shader that never bound one under that name. A switch keeps binding what it showed, pinned
    /// until the new file lands, then idle; a switch to a broken file samples blank. A node removed
    /// mid-decode lets both go.
    #[test]
    fn a_switched_sampler_holds_its_last_texture_until_the_new_file_lands() {
        use crate::layout::paint::{ShaderRole, init_headless_egl, text_painter};
        use crate::layout::scene::NodeId;
        use crate::text::shaping::ShapingHandle;

        let Some(instance) = init_headless_egl(64, 64) else { return };
        let shaping = ShapingHandle::spawn();
        let Some(mut painter) = text_painter(&instance, &shaping, 64, 64) else { return };
        let dir = tempfile::tempdir().unwrap();
        let [a, b, c, bad] = ["a.png", "b.png", "c.png", "bad.png"].map(|name| dir.path().join(name));
        for (path, edge) in [(&a, 2), (&b, 3), (&c, 4)] {
            ::image::RgbaImage::from_pixel(edge, edge, ::image::Rgba([0, 0, 255, 255])).save(path).unwrap();
        }
        std::fs::write(&bad, b"not a png").unwrap();
        let mut cache = ImageCache::new();
        if cache.pool.workers == 0 {
            return;
        }
        cache.set_texture_budget(0);
        let node = (NodeId::test(1), ShaderRole::Node);
        let land = |cache: &mut ImageCache, canvas: &mut Canvas<OpenGl>, path: &Path| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !cache.poll().iter().any(|landed| landed == path) {
                assert!(Instant::now() < deadline, "{path:?} never landed");
                std::thread::yield_now();
            }
            cache.upload_landed(canvas);
            cache.sampler(canvas, node, "tex", path)
        };
        assert!(cache.sampler(painter.canvas_mut(), node, "tex", &a).is_none(), "nothing to hold on first draw");
        assert!(cache.sampler(painter.canvas_mut(), node, "tex", &a).is_none(), "nor on the next");
        assert_eq!(cache.waits(), 2, "each draw met the pending decode");
        let shown_a = land(&mut cache, painter.canvas_mut(), &a).expect("bound once landed");
        assert_eq!(cache.waits(), 2, "a decoded file binds without waiting");
        let [key_a, key_b, key_c] = [&a, &b, &c].map(|path| cache.key_for(&ImageRequest::sampler(path)));

        // A full map of entries newer than a: b's pending slot evicts the coldest one not asked
        // this paint, which must not be the a the switch is about to hold.
        for n in 0.. {
            if cache.entries.len() >= CACHE_CAPACITY {
                break;
            }
            cache.insert(key(format!("/filler/{n}.png"), 0, FileVersion::default()), Slot::Failed);
        }
        cache.begin_paint();
        assert_eq!(cache.sampler(painter.canvas_mut(), node, "tex", &b), Some(shown_a), "the switch holds a");
        let effect = (NodeId::test(1), ShaderRole::Effect);
        assert!(cache.sampler(painter.canvas_mut(), effect, "tex", &b).is_none(), "its effect.shader holds its own");
        cache.trim(|| vec![ImageRequest::sampler(&b)]);
        assert!(cache.entries.contains_key(&key_a), "pinned while b decodes, though no list names it");
        let shown_b = land(&mut cache, painter.canvas_mut(), &b).expect("bound once landed");
        assert_eq!(painter.canvas_mut().image_size(shown_b).ok(), Some((3, 3)));
        cache.trim(|| vec![ImageRequest::sampler(&b)]);
        assert!(!cache.entries.contains_key(&key_a), "idle once b landed");

        assert_eq!(cache.sampler(painter.canvas_mut(), node, "tex", &bad), Some(shown_b));
        assert!(land(&mut cache, painter.canvas_mut(), &bad).is_none(), "a broken file samples blank, not b");

        assert!(cache.sampler(painter.canvas_mut(), node, "tex", &b).is_some(), "b is still decoded");
        assert!(cache.sampler(painter.canvas_mut(), node, "tex", &c).is_some());
        cache.begin_paint();
        cache.trim(Vec::new);
        assert!(cache.held.is_empty(), "the removed node's samplers are forgotten");
        assert!(!cache.entries.contains_key(&key_b) && !cache.entries.contains_key(&key_c), "and both slots go");
        assert!(!cache.pool.wanted.lock().unwrap().contains(&key_c), "c's decode is cancelled");
    }

    /// ADR-0430. A sampler a full pipeline turns away records no slot, so it is reported for its
    /// surface's next paint to draw again, and that draw queues it.
    #[test]
    fn a_refused_sampler_is_reported_until_a_draw_queues_it() {
        use crate::layout::paint::{ShaderRole, init_headless_egl, text_painter};
        use crate::layout::scene::NodeId;
        use crate::text::shaping::ShapingHandle;

        let Some(instance) = init_headless_egl(64, 64) else { return };
        let shaping = ShapingHandle::spawn();
        let Some(mut painter) = text_painter(&instance, &shaping, 64, 64) else { return };
        let dir = tempfile::tempdir().unwrap();
        let wall = dir.path().join("wall.png");
        std::fs::write(&wall, PIL_2X2_RGBA_PNG).unwrap();
        let mut cache = ImageCache::new();
        if cache.pool.workers == 0 {
            return;
        }
        let fillers: Vec<_> = (0..super::super::MAX_INFLIGHT_DECODES as u32)
            .map(|n| key(format!("/busy/{n}.png"), 0, FileVersion::default()))
            .collect();
        fillers.iter().for_each(|filler| assert!(cache.admit(filler)));
        let node = (NodeId::test(1), ShaderRole::Node);
        for _ in 0..2 {
            assert!(cache.sampler(painter.canvas_mut(), node, "tex", &wall).is_none());
        }
        assert!(cache.take_deferred().is_some());
        assert_eq!(cache.take_refused(), std::slice::from_ref(&wall), "once, however often it was turned away");
        fillers.iter().for_each(|filler| cache.unwant(filler));
        assert!(cache.sampler(painter.canvas_mut(), node, "tex", &wall).is_none(), "queued now");
        assert!(cache.take_refused().is_empty());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cache.poll().contains(&wall) {
            assert!(Instant::now() < deadline, "the sampler never landed");
            std::thread::yield_now();
        }
        cache.upload_landed(painter.canvas_mut());
        assert!(cache.sampler(painter.canvas_mut(), node, "tex", &wall).is_some());
    }

    /// ADR-0183. The capacity bound never sees the pin list, so it evicts by what has been asked
    /// for least recently rather than by what was inserted first -- otherwise the entry most
    /// certain to be on screen, the wallpaper put up before everything else, is the first to go
    /// when a picker fills the map.
    #[test]
    fn the_capacity_bound_evicts_the_coldest_entry_and_not_the_oldest_one() {
        // Negative entries only: `ImageId` has no public constructor.
        let mut cache = ImageCache::new();
        let first = key("/tmp/0.png", 0, FileVersion::default());
        for n in 0..CACHE_CAPACITY {
            cache.insert(key(format!("/tmp/{n}.png"), 0, FileVersion::default()), Slot::Failed);
        }

        // Asked for again, the way a mapped surface asks for what it draws every frame.
        cache.begin_paint();
        cache.tick += 1;
        let hit = cache.tick;
        cache.entries.get_mut(&first).unwrap().last_hit = hit;

        // Ten more at the bound, so ten entries have to go.
        for n in CACHE_CAPACITY..(CACHE_CAPACITY + 10) {
            cache.insert(key(format!("/tmp/{n}.png"), 0, FileVersion::default()), Slot::Failed);
        }
        assert_eq!(cache.entries.len(), CACHE_CAPACITY);
        assert_eq!(
            cache.census().failed,
            CACHE_CAPACITY + 10,
            "eviction frees a failed slot, it does not un-fail the load"
        );
        let newest = key(format!("/tmp/{}.png", CACHE_CAPACITY + 9), 0, FileVersion::default());
        assert!(cache.entries.contains_key(&newest));
        assert!(cache.entries.contains_key(&first), "the oldest insert survives, because it is still being asked for");
        for n in 1..=10 {
            assert!(
                !cache.entries.contains_key(&key(format!("/tmp/{n}.png"), 0, FileVersion::default())),
                "the ten coldest go instead, /tmp/{n}.png among them"
            );
        }
    }

    fn keyed(candidates: &[(CacheKey, usize, u64)]) -> impl Iterator<Item = (&CacheKey, usize, u64)> {
        candidates.iter().map(|(key, bytes, last_hit)| (key, *bytes, *last_hit))
    }

    #[test]
    fn victims_evict_idle_textures_oldest_first_never_pinned_ones_and_a_pin_is_by_path_and_box() {
        {
            // Three 12 MB wallpapers plus tiles: shown is pinned, tiles were asked after the older
            // wallpaper, so the older wallpaper goes first without touching tiles.
            let mb = 1 << 20;
            let v = FileVersion::default();
            let old = key("/w/old.jpg", 1920, v);
            let older = key("/w/older.jpg", 1920, v);
            let shown = key("/w/shown.jpg", 1920, v);
            let tiles = key("/w/tiles.png", 232, v);
            let candidates = vec![
                (older.clone(), 12 * mb, 1),
                (old.clone(), 12 * mb, 2),
                (tiles.clone(), 7 * mb, 3),
                (shown.clone(), 12 * mb, 4),
            ];
            let pinned = HashSet::from([shown.clone()]);
            // 31 MB idle against a 19 MB budget: the oldest goes and the rest stay.
            let out = victims(keyed(&candidates), 19 * mb, &pinned);
            assert_eq!(out, vec![older.clone()]);
            // A tighter budget takes the next oldest, then the tiles, and stops at pinned even while
            // over budget: oversized working sets do not thrash.
            let out = victims(keyed(&candidates), 5 * mb, &pinned);
            assert_eq!(out, vec![older, old, tiles]);
            // Idle already under budget, nothing moves -- and the pinned 12 MB is not charged for.
            assert!(victims(keyed(&candidates), 31 * mb, &pinned).is_empty());
        }

        {
            // A cover wallpaper is one screenful and so is the budget on a 3440x1440 output. If the pin
            // counted, every icon would go and the cache would still be over, for nothing back.
            let mb = 1 << 20;
            let v = FileVersion::default();
            let budget = 19 * mb;
            let mut candidates = vec![(key("/w/shown.jpg", 3440, v), budget, 99)];
            candidates.extend((0..11).map(|n| (key(format!("/i/{n}.png"), 32, v), 4 << 10, n)));
            let pinned = HashSet::from([candidates[0].0.clone()]);

            assert!(
                victims(keyed(&candidates), budget, &pinned).is_empty(),
                "44 KB of idle icons beside a pin that fills the budget is not a reason to evict any of them"
            );
        }

        {
            let v = FileVersion::default();
            let full = key("/w/a.jpg", 1920, v);
            let tile = key("/w/a.jpg", 232, v);
            let pinned = HashSet::from([full.clone()]);
            let out = victims(keyed(&[(full.clone(), 10, 1), (tile.clone(), 10, 2)]), 5, &pinned);
            assert_eq!(out, vec![tile]);
        }
    }

    #[test]
    fn compatible_stand_in_rejects_mismatched_fit_inside() {
        let (a, b) = (key("/a.png", 100, FileVersion::default()), key("/a.png", 200, FileVersion::default()));
        let fit = CacheKey { fit_inside: true, ..b.clone() };
        assert!(compatible_stand_in(&a, &b) && !compatible_stand_in(&a, &fit) && !compatible_stand_in(&fit, &a));
        assert!(compatible_stand_in(&fit, &CacheKey { fit_inside: true, ..a }));
    }
}
