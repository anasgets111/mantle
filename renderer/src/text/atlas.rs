//! Glyph rasterization and GPU texture atlas management, via FemtoVG.
//!
//! FemtoVG owns its glyph atlas entirely internally (see ADR-0012): rasterized glyphs pack
//! into private atlas pages that start at a fixed size and grow by adding further pages, not by
//! expanding one large texture. There is no public API to configure a single fixed-size page.
//! What it draws is Parley's (ADR-0211): `fill_glyph_run` takes glyphs another shaper placed,
//! so femtovg rasterizes and packs, and shapes nothing.

mod pool;

use rustc_hash::FxHashMap as HashMap;
use std::error::Error;
use std::ffi::c_void;
use std::ops::Range;
use std::rc::Rc;
use unicode_segmentation::UnicodeSegmentation;

use femtovg::renderer::OpenGl;
use femtovg::{Canvas, FontId, ImageId, Paint, Path, PositionedGlyph, TextContext};
use glow::HasContext;
use shared::debug;
use skrifa::bitmap::BitmapData;
use skrifa::color::ColorGlyphFormat;
use skrifa::instance::Size;
use skrifa::{FontRef, GlyphId, MetadataProvider};

pub(crate) use pool::LAYER_BYTES;
#[cfg(test)]
pub(crate) use pool::LAYER_PAINTS;
use pool::{KeptLayer, KeptSource, PoolKey, Pooled};

use crate::layout::field_rows;
use crate::layout::node::{CaretStyle, Rgba, StyleRun, TextAlign, Typeface, font_runs};
use crate::layout::paint::DrawCmd;
use crate::text::shaping::{
    FontFace, Glyph, ShapedLine, ShapingHandle, caret_thickness, caret_x, cluster_span, clusters,
};

use crate::geometry::{LogicalRect, snap_to_physical};
/// A FemtoVG canvas bound to the calling thread's current EGL/GL context, with every face the
/// shaping worker can place a glyph in registered and ready to draw with.
pub struct TextPainter {
    canvas: Canvas<OpenGl>,
    gl: Rc<glow::Context>,
    /// Scratch textures are registered with femtovg by name, so this painter owns their deletion,
    /// each with the framebuffer that cleared it, kept for `read_target`'s blits.
    scratch_textures: HashMap<ImageId, (glow::Texture, glow::Framebuffer)>,
    /// femtovg's id for each face and the face itself, keyed by the worker's mapped fontdb id (ADR-0211).
    faces: HashMap<fontdb::ID, (FontId, FontFace)>,
    /// The shaping worker's face-set generation this was built from, so [`TextPainter::sync`] can
    /// tell in one atomic load whether femtovg's registry is behind.
    generation: u64,
    /// femtovg's font registry, kept so a family first named at runtime can be added without
    /// rebuilding the canvas and losing its warm glyph atlas.
    text_context: TextContext,
    /// The `FontId` already registered for each `(FontData::addr, face index)`, so
    /// [`TextPainter::sync`] adds only what femtovg does not hold yet.
    ///
    /// Not an optimisation: `add_shared_font_with_index` is `self.fonts.insert(font)` into a
    /// `SlotMap`, which mints a new key every call and never dedups by bytes. Re-registering the
    /// whole list would re-parse every face, strand the previous entries in the slot map for the
    /// life of the surface, and call femtovg's `clear_caches` once per face (ADR-0144).
    registered: HashMap<(usize, u32), FontId>,
    /// The worker and memo that measured each line, asked again for its glyphs and its faces.
    shaping: ShapingHandle,
    /// `layout::paint::canvas::offscreen::draw_clipped`'s offscreen targets, kept between paints and keyed by
    /// allocated size (ADR-0217, ADR-0370). Here, not beside `ImageCache`, because the ids belong
    /// to `canvas` and have to die with it.
    scratch: HashMap<PoolKey, Pooled<ImageId>>,
    /// Paints by every surface, which orders the sizes past the pool's caps for eviction. Not a timer.
    paints: u64,
    /// Each surface's own paints, which a pooled size ages by: a surface that paints rarely keeps
    /// its sizes however often another one paints.
    painted: HashMap<String, u64>,
    /// `layout::paint::canvas::draw_layer`'s finished images, kept here beside `scratch` for the
    /// same reason (ADR-0258).
    layers: Vec<KeptLayer>,
    /// Unfiltered layer subtrees kept only while their filter parameters tween (#198).
    sources: Vec<KeptSource>,
    /// Subtrees of layers retired on the current paint of a surface, used to detect active filter
    /// tweens without retaining unfiltered sources for static layers.
    retired_layers: Vec<Vec<DrawCmd>>,
    /// Gradient boxes drawn directly, with their surface's paint: one drawn again on the next
    /// paint is kept as a raster (ADR-0427).
    drawn_boxes: Vec<(String, DrawCmd, u64)>,
    /// `GL_MAX_TEXTURE_SIZE`: femtovg 0.27 creates a larger texture without checking, and its
    /// framebuffer comes out incomplete, so the subtree drew into the parent with no clip.
    max_texture: usize,
}

/// What [`TextPainter::draw_text`] draws, apart from where: one `Draw::Text` command's worth,
/// borrowed rather than cloned out of it.
pub struct TextDraw<'a> {
    pub text: &'a str,
    pub runs: &'a [StyleRun],
    pub face: &'a Typeface,
    pub color: Rgba,
    /// What the colours were already multiplied by; a colour glyph ignores them.
    pub opacity: f32,
    pub align: TextAlign,
    /// A focused plain `textfield`'s `(anchor, caret, upstream)` (ADR-0236, [`field_rows::row_of`]).
    pub caret: Option<(usize, usize, bool)>,
    /// The blink's phase: off drops the bar and keeps the selection and scroll.
    pub caret_on: bool,
    pub caret_style: CaretStyle,
    /// A `multiline` field's wrap width and row scroll, logical px.
    pub wrap: Option<(f32, f32)>,
    /// A `text`'s, which layout has shaped; a field's is typed since.
    pub laid_out: bool,
}

/// Composites a run at the text's opacity, given its ink bounds and the draw at full opacity (#216).
pub type FadeLayer<'a> = &'a mut dyn FnMut(&mut TextPainter, LogicalRect, &dyn Fn(&mut TextPainter));

/// Registers every face of `font_chain` femtovg does not hold yet, and maps each face's shaping id
/// to its `FontId`. `registered` carries the ids femtovg minted across calls, because it mints a
/// new one every time it is asked (see [`TextPainter::registered`]).
fn register(
    text_context: &TextContext,
    registered: &mut HashMap<(usize, u32), FontId>,
    font_chain: Vec<FontFace>,
) -> HashMap<fontdb::ID, (FontId, FontFace)> {
    let mut faces = HashMap::with_capacity_and_hasher(font_chain.len(), Default::default());
    for face in font_chain {
        let key = (face.data.addr(), face.index);
        let id = match registered.get(&key) {
            Some(id) => *id,
            None => match text_context.add_shared_font_with_index(face.data.clone(), face.index) {
                Ok(id) => {
                    registered.insert(key, id);
                    id
                }
                // fontdb accepts faces femtovg's parser refuses; that one draws nothing, the rest draw.
                Err(e) => {
                    debug!(2; "font chain: femtovg refused face {:?}, skipped: {e}", face.id);
                    continue;
                }
            },
        };
        faces.insert(face.id, (id, face));
    }
    faces
}

/// The spans under the line-relative bytes `range`, one per visually contiguous stretch: bidi can
/// split a run around text that is not in it (ADR-0211). `glyphs` are in visual order. A cluster
/// partly in `range`, as a ligature joining a struck letter to a plain one, gives the share of its
/// width those graphemes hold, as Parley splits a ligature's advance evenly over them. `text` is
/// what the glyphs' byte offsets index.
pub(crate) fn x_spans(text: &str, glyphs: &[Glyph], range: Range<usize>) -> Vec<(f32, f32)> {
    let graphemes = |from: usize, to: usize| text.get(from..to).map_or(to - from, |s| s.graphemes(true).count());
    let mut spans: Vec<(f32, f32)> = Vec::new();
    let mut open = false;
    for cluster in clusters(glyphs) {
        let (start, end) = (cluster[0].start as usize, cluster[0].end as usize);
        let (lo, hi) = (start.max(range.start), end.min(range.end));
        if lo >= hi {
            open = false;
            continue;
        }
        let (x0, x1) = cluster_span(cluster);
        let share = |at: usize| graphemes(start, at) as f32 / graphemes(start, end) as f32 * (x1 - x0);
        // A covered edge is the cluster's own, never one rebuilt in floats, so abutting clusters
        // meet exactly. Only a stretch reaching the right edge runs on into the next cluster: the
        // uncovered half of a ligature between them is not bridged.
        let (left_in, right_in) = match cluster[0].rtl {
            false => (lo == start, hi == end),
            true => (hi == end, lo == start),
        };
        let a = match (left_in, cluster[0].rtl) {
            (true, _) => x0,
            (false, false) => x0 + share(lo),
            (false, true) => x1 - share(hi),
        };
        let b = match (right_in, cluster[0].rtl) {
            (true, _) => x1,
            (false, false) => x0 + share(hi),
            (false, true) => x1 - share(lo),
        };
        match spans.last_mut().filter(|_| open && left_in) {
            Some(span) => *span = (span.0.min(a), span.1.max(b)),
            None => spans.push((a, b)),
        }
        open = right_in;
    }
    spans.retain(|(x0, x1)| x0 < x1);
    spans
}

/// The underlines and strike-throughs `runs` draw on `laid`, as `(x, y, width, tint)` rects
/// `thickness` tall, with the line at `left` and `baseline` in buffer px. `text` is the paragraph
/// starting at byte `line_start`. Both lines take the underline's weight, so a run with both draws
/// them alike.
fn decorations(
    (text, line_start, laid): (&str, usize, &ShapedLine),
    runs: &[StyleRun],
    strikes: &[(fontdb::ID, u32, f32)],
    color: Rgba,
    (left, baseline, scale): (f32, f32, f32),
    thickness: f32,
) -> Vec<(f32, f32, f32, Rgba)> {
    let mut rects = Vec::new();
    for run in runs.iter().filter(|run| run.underline || run.strikethrough) {
        let range = run.range.start.saturating_sub(line_start)..run.range.end.saturating_sub(line_start);
        // At the face instance most of the run's glyphs here are in, as Pango weighs one across
        // fonts: a fallback icon in the run does not move it, and a neighbour in another font never
        // does. Counted in one pass, and only for a run that strikes.
        let mut counts: Vec<((fontdb::ID, u32), usize)> = Vec::new();
        for glyph in laid.glyphs.iter().filter(|glyph| run.strikethrough && selected(glyph, range.start, range.end)) {
            match counts.iter_mut().find(|(key, _)| *key == (glyph.face, glyph.coords)) {
                Some((_, count)) => *count += 1,
                None => counts.push(((glyph.face, glyph.coords), 1)),
            }
        }
        let face = counts.iter().max_by_key(|(_, count)| *count).map(|(key, _)| *key);
        let centre = strikes.iter().find(|(id, coords, _)| Some((*id, *coords)) == face).map_or(0.0, |strike| strike.2);
        let lines = [
            (run.underline, (baseline + thickness).round()),
            (run.strikethrough, (baseline - centre * scale - thickness / 2.0).round()),
        ];
        for (x0, x1) in x_spans(text, &laid.glyphs, range) {
            for (_, y) in lines.iter().filter(|(on, _)| *on) {
                rects.push((left + x0 * scale, *y, (x1 - x0) * scale, run.color.unwrap_or(color)));
            }
        }
    }
    rects
}

impl TextPainter {
    /// `load_fn` must resolve GL function pointers against a context that's already current on
    /// this thread -- FemtoVG doesn't make any context current itself.
    ///
    /// Registers `shaping`'s own `font_chain_data()`, so every face a glyph can name is one femtovg
    /// holds (ADR-0211). Errors if femtovg loads none of it -- there would be nothing to draw with.
    ///
    /// Registers through a `TextContext` and `add_shared_font_with_index` rather than
    /// `Canvas::add_font_mem`, because `add_font_mem` is `data.to_owned()` inside femtovg: it
    /// would give the canvas a private copy of every font file and undo the sharing `FontData`
    /// exists for. `Canvas::add_font_mem` is the only route femtovg exposes on the canvas itself,
    /// so reaching the shared API means building the context first and handing it over.
    pub fn new(
        load_fn: impl FnMut(&str) -> *const c_void,
        gl: Rc<glow::Context>,
        width: u32,
        height: u32,
        shaping: ShapingHandle,
    ) -> Result<Self, Box<dyn Error>> {
        // SAFETY: femtovg loads every GL entry point through `load_fn` and calls them on this
        // thread. The caller binds the context with `eglMakeCurrent` before constructing this
        // (`wayland::surface::ensure_bound`, or the headless EGL helper in paint's tests),
        // and the renderer is used only from that same thread. `gl` is that context.
        let (max_texture, renderer) =
            unsafe { (gl.get_parameter_i32(glow::MAX_TEXTURE_SIZE), OpenGl::new_from_function(load_fn)?) };
        let text_context = TextContext::default();
        let mut canvas = Canvas::new_with_text_context(renderer, text_context.clone())?;
        canvas.set_size(width, height, 1.0);
        let mut registered = HashMap::default();
        // Generation before faces: a face loaded between the two reads leaves this behind, not ahead.
        let generation = shaping.font_generation();
        let faces = register(&text_context, &mut registered, shaping.font_chain_data());
        if faces.is_empty() {
            return Err("TextPainter::new requires at least one loaded font".into());
        }
        Ok(Self {
            canvas,
            gl,
            scratch_textures: HashMap::default(),
            faces,
            generation,
            text_context,
            registered,
            shaping,
            scratch: HashMap::default(),
            paints: 0,
            painted: HashMap::default(),
            layers: Vec::new(),
            sources: Vec::new(),
            retired_layers: Vec::new(),
            drawn_boxes: Vec::new(),
            max_texture: usize::try_from(max_texture).unwrap_or(0),
        })
    }

    /// The largest side, in pixels, a texture this context can hold.
    pub fn max_texture(&self) -> usize {
        self.max_texture
    }

    /// Lowers [`TextPainter::max_texture`], so a test can pass it without a gigabyte target.
    #[cfg(test)]
    pub fn cap_texture(&mut self, side: usize) {
        self.max_texture = side;
    }

    /// The shaping-worker face-set generation this painter's femtovg registry is built from.
    #[cfg(test)]
    pub fn font_generation(&self) -> u64 {
        self.generation
    }

    /// Registers any faces the shaping worker has loaded since this painter was built (ADR-0144).
    pub fn sync(&mut self) {
        let generation = self.shaping.font_generation();
        if generation == self.generation {
            return;
        }
        let font_chain = self.shaping.font_chain_data();
        if font_chain.is_empty() {
            return;
        }
        debug!("syncing fonts to generation {generation}");
        self.faces = register(&self.text_context, &mut self.registered, font_chain);
        self.generation = generation;
        // A face landed in the background can fill what a kept raster drew as a box (#55).
        for (.., (casts, content), _, _, _) in std::mem::take(&mut self.layers) {
            for id in casts.into_iter().chain([content]) {
                self.delete_scratch(id);
            }
        }
        for (_, _, _, id, _) in std::mem::take(&mut self.sources) {
            self.delete_scratch(id);
        }
    }

    /// Updates the canvas's viewport to match the surface's current size. Cheap and idempotent --
    /// callers should call this every frame rather than caching a size from construction time.
    pub fn resize(&mut self, width: u32, height: u32) {
        self.canvas.set_size(width, height, 1.0);
    }

    /// The same canvas `draw_text` fills text onto, exposed so `layout::paint`'s tree walk can
    /// draw a node's background/border on it too (ADR-0023): one canvas per surface, shared by
    /// every paint operation, not one per property kind.
    pub fn canvas_mut(&mut self) -> &mut Canvas<OpenGl> {
        &mut self.canvas
    }

    /// femtovg's id for a face the shaping worker names -- the test seam for checking a face
    /// reached the painter, and kept the id it was first given.
    #[cfg(test)]
    pub fn font_id(&self, face: fontdb::ID) -> Option<FontId> {
        self.faces.get(&face).map(|(id, _)| *id)
    }

    /// Draws `text` with its snapped top-left corner at `rect`'s origin, in `color`, row by row.
    /// `rect` is in buffer pixels; the shaped glyphs are logical, so `scale` places and rasterizes them.
    /// Does not flush or swap buffers: `layout::paint`'s tree walk draws a whole surface's worth of
    /// nodes onto this same canvas and flushes once at the end.
    ///
    /// Rows are the glyphs [`ShapingHandle::shape_lines`] laid out, so measurement and paint share
    /// one shaper (ADR-0211); `runs` (ADR-0104) colour and decorate by the byte each glyph came from.
    /// A run holding a colour glyph in a faded text goes to `layer` instead.
    pub fn draw_text(&mut self, line: TextDraw<'_>, rect: LogicalRect, scale: f32, layer: FadeLayer<'_>) {
        let TextDraw { text, runs, face, color, opacity, align, caret, caret_on, caret_style, wrap, laid_out } = line;
        let Typeface { font_size, line_height, .. } = *face;
        let physical = snap_to_physical(rect, 1.0);
        let step = line_height * scale;
        let thickness = caret_thickness(font_size) * scale;
        let bar_width = caret_style.width * scale;

        let width = wrap.map(|(width, _)| width);
        let shaping = if laid_out { &self.shaping.quiet() } else { &self.shaping };
        let shaped_lines = shaping.shape_lines(text, &font_runs(runs), face, width);

        // A multiline field's rows: which one the caret is on, and how far they scroll up.
        let (caret_row, top) = match wrap {
            Some((_, scroll)) => {
                let rows = field_rows::rows(text, &shaped_lines);
                let scrolled =
                    field_rows::clamp_scroll(scroll * scale, rows.len(), step, (physical.y1 - physical.y0) as f32);
                (caret.map(|(_, at, upstream)| field_rows::row_of(&rows, at, upstream)), physical.y0 as f32 - scrolled)
            }
            None => (None, physical.y0 as f32),
        };
        let x1 = wrap.map_or(physical.x1 as f32, |(width, _)| physical.x0 as f32 + width * scale);
        let mut row = 0;
        for (line_start, shaped) in shaped_lines.iter() {
            let line_start = *line_start;
            let paragraph = text.get(line_start..).unwrap_or_default();
            for laid in shaped.shaped.iter() {
                let baseline = top + row as f32 * step + laid.baseline * scale;
                row += 1;
                // A `textfield`'s selection and caret, in the ink the field already declared for
                // its text (ADR-0236). A draft holds no newline, so only the first row has either.
                // A multiline selection spans rows, its offsets counted from each paragraph's start.
                let top = baseline - laid.baseline * scale;
                let selection = match wrap {
                    Some(_) => {
                        caret.map(|(anchor, at, _)| (anchor.saturating_sub(line_start), at.saturating_sub(line_start)))
                    }
                    None => caret.filter(|_| row == 1).map(|(anchor, at, _)| (anchor, at)),
                };
                let bar_here = wrap.is_none() || caret_row == Some(row - 1);
                // Past the width that fits, the line follows the caret rather than its alignment,
                // or the end of a long draft is drawn outside the field it belongs to (ADR-0236).
                let left = match selection.filter(|_| wrap.is_none()) {
                    Some((_, at)) => crate::layout::hit::field_line_left(
                        paragraph,
                        Some(laid),
                        align,
                        physical.x0 as f32,
                        physical.x1 as f32,
                        at,
                        caret_style.width,
                        scale,
                    ),
                    None => align.line_left(laid.rtl, physical.x0 as f32, x1, laid.width * scale),
                };
                // Behind the glyphs, so the words inside it stay readable. One rect per visually
                // contiguous stretch: a selection crossing a direction change is not one box.
                if let Some((lo, hi)) = selection.map(|(anchor, at)| (anchor.min(at), anchor.max(at))) {
                    for (x0, x1) in x_spans(paragraph, &laid.glyphs, lo..hi) {
                        self.fill(
                            left + x0 * scale,
                            top,
                            (x1 - x0) * scale,
                            step,
                            0.0,
                            caret_style.selection.unwrap_or(Rgba { a: color.a * 0.3, ..color }),
                        );
                    }
                }
                let style = |start: usize| runs.iter().find(|run| run.range.contains(&(line_start + start)));
                let selected_text = caret_style.selected_text.zip(selection.map(|(a, b)| (a.min(b), a.max(b))));
                let key = |glyph: &Glyph| {
                    let ink = match selected_text {
                        Some((ink, (lo, hi))) if selected(glyph, lo, hi) => ink,
                        _ => style(glyph.start as usize).and_then(|run| run.color).unwrap_or(color),
                    };
                    (glyph.face, glyph.coords, ink)
                };
                for group in laid.glyphs.chunk_by(|a, b| key(a) == key(b)) {
                    let glyphs = group.iter().map(|glyph| PositionedGlyph {
                        x: left + glyph.x * scale,
                        y: baseline + glyph.y * scale,
                        glyph_id: glyph.id,
                    });
                    let (face, coords, tint) = key(&group[0]);
                    let (coords, em) = (&shaped.coords[coords as usize], font_size * scale);
                    if opacity < 1.0 && self.any_colour(face, group) {
                        let (first, last) = (&group[0], &group[group.len() - 1]);
                        // ponytail: an em of room around the line; upgrade: the glyphs' own bounds.
                        let ink = LogicalRect {
                            x: left + first.x * scale - em,
                            y: baseline - 2.0 * em,
                            width: (last.x + last.advance - first.x) * scale + 2.0 * em,
                            height: 3.0 * em,
                        };
                        // Whole, for an outline drawn beside or in place of the colour one.
                        let whole = Rgba { a: tint.a / opacity, ..tint };
                        layer(self, ink, &|painter| painter.fill_run(face, coords, whole, glyphs.clone(), em));
                    } else {
                        self.fill_run(face, coords, tint, glyphs, em);
                    }
                }
                // Over them, so a glyph's side bearing cannot swallow it.
                if let Some((.., at)) = selection.filter(|_| caret_on && bar_here) {
                    let height = caret_style.bar_height(line_height) * scale;
                    self.fill(
                        left + caret_x(paragraph, laid, at) * scale,
                        top + (step - height) / 2.0,
                        bar_width,
                        height,
                        caret_style.radius * scale,
                        caret_style.color,
                    );
                }

                let at = (left, baseline, scale);
                let line = (paragraph, line_start, laid);
                for (x, y, width, tint) in decorations(line, runs, &shaped.strikes, color, at, thickness) {
                    self.fill(x, y, width, thickness, 0.0, tint);
                }
            }
        }
    }

    /// Whether femtovg draws any of `glyphs` in its own colours: a `COLR` v0 or a colour bitmap
    /// glyph, the two its rasterizer asks for.
    fn any_colour(&self, face: fontdb::ID, glyphs: &[Glyph]) -> bool {
        let Some((_, face)) = self.faces.get(&face) else { return false };
        let Ok(font) = FontRef::from_index(face.data.as_ref(), face.index) else { return false };
        let (outlines, bitmaps) = (font.color_glyphs(), font.bitmap_strikes());
        glyphs.iter().any(|glyph| {
            let id = GlyphId::from(glyph.id);
            outlines.get_with_format(id, ColorGlyphFormat::ColrV0).is_some()
                || bitmaps
                    .glyph_for_size(Size::unscaled(), id)
                    .is_some_and(|glyph| !matches!(glyph.data, BitmapData::Mask(_)))
        })
    }

    /// One filled rectangle, rounded by `radius` (femtovg squares off a zero one): an underline, a strike-through, a caret, or the highlight behind a selection.
    fn fill(&mut self, x: f32, y: f32, width: f32, height: f32, radius: f32, color: Rgba) {
        let mut path = Path::new();
        path.rounded_rect(x, y, width, height, radius);
        self.canvas.fill_path(&path, &Paint::color(color.into()));
    }

    /// Draws `glyphs` in `face` at the axis `coords` Parley shaped them at; a face femtovg never
    /// registered draws nothing.
    fn fill_run(
        &mut self,
        face: fontdb::ID,
        coords: &[i16],
        tint: Rgba,
        glyphs: impl IntoIterator<Item = PositionedGlyph>,
        font_size: f32,
    ) {
        let Some((font, _)) = self.faces.get(&face) else { return };
        let mut paint = Paint::color(tint.into());
        paint.set_font_size(font_size);
        let _ = self.canvas.fill_glyph_run(*font, coords, glyphs, &paint);
    }
}

/// Whether `glyph` lies in the selected bytes `lo..hi`.
fn selected(glyph: &Glyph, lo: usize, hi: usize) -> bool {
    lo < hi && (glyph.start as usize) < hi && glyph.end as usize > lo
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run bidi splits around other text is drawn piece by piece, never across the text between
    /// the pieces -- for an underline, and for the selection behind a `textfield` (ADR-0236).
    #[test]
    fn a_run_split_around_other_text_is_drawn_under_each_piece() {
        let glyph = |x: f32, start: u32| Glyph {
            face: fontdb::ID::dummy(),
            coords: 0,
            id: 0,
            x,
            y: 0.0,
            advance: 10.0,
            start,
            end: start + 1,
            rtl: false,
        };
        let glyphs = [glyph(0.0, 4), glyph(10.0, 5), glyph(20.0, 0), glyph(30.0, 6)];
        assert_eq!(x_spans("", &glyphs, 4..9), vec![(0.0, 20.0), (30.0, 40.0)]);
        assert_eq!(x_spans("", &glyphs, 9..10), Vec::new());
        // Bytes 4..7 are contiguous in the source and two boxes on screen, which is why a
        // selection cannot be one rect.
        let (lo, hi) = (4, 7);
        assert_eq!(
            x_spans("", &glyphs, lo..hi),
            vec![(0.0, 20.0), (30.0, 40.0)],
            "one rect per visually contiguous stretch"
        );
        // Half-open: the glyph ending at `lo` and the one starting at `hi` are outside it.
        assert_eq!(x_spans("", &glyphs, 1..5), vec![(0.0, 10.0)]);
    }
}
