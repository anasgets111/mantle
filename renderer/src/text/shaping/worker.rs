use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use parley::fontique::{Blob, CharmapIndex, Collection, CollectionOptions, FamilyId};
use parley::setting::Tag;
use parley::{
    FontContext, FontFamilyName, FontStyle, FontVariation, FontWeight, Layout, LayoutContext, LineHeight, OverflowWrap,
    StyleProperty,
};
use shared::debug;

use super::presentation::{Presentation, has_colour, presentations};
use super::{FontData, FontFace, Glyph, SHAPE_CACHE_CAPACITY, ShapeRequest, ShapeResult, ShapedLine};
use crate::text::fonts::{self, ResolvedFonts};

/// Everything the worker thread knows about fonts: the declared chain's database and primary, the
/// families nodes have named so far, and the face list femtovg is handed.
///
/// One value rather than five locals in the loop, because replacing the chain has to replace all of
/// them together: a `families` map kept across a `set_chain` would point at faces that went down
/// with the old database.
pub(super) struct WorkerFonts {
    pub(super) db: fontdb::Database,
    font_context: FontContext,
    layout_context: LayoutContext<()>,
    /// A Parley font is identified by its mapped file and collection index.
    faces: HashMap<(u64, u32), fontdb::ID>,
    charmaps: HashMap<(u64, u32), CharmapIndex>,
    /// Every Fontique family registered, so a face joining one is told from a new family.
    family_ids: HashSet<FamilyId>,
    /// Bumped when a face joins a registered family: every unboxed result may pick it now (#133).
    restyles: Arc<AtomicU64>,
    blobs: HashMap<usize, Blob<u8>>,
    /// Each family, and whether its first face has colour glyphs.
    family_names: Vec<(String, bool)>,
    colour_faces: HashSet<fontdb::ID>,
    pub(super) primary_family: String,
    /// What each family a node named resolved to, or `None` for one nothing answered. Both
    /// outcomes are remembered, so a font that is simply not installed costs one `fc-match` rather
    /// than one per measurement.
    families: HashMap<Arc<str>, Option<String>>,
    /// Every file already loaded, so `load_chain` can tell a new one from a repeat.
    loaded_paths: HashSet<PathBuf>,
    /// The faces of the config's font files, which a named family resolves to before fontconfig.
    registered: Vec<fontdb::FaceInfo>,
    /// Codepoints already looked up by [`WorkerFonts::cover`], found or not, so one nothing on the
    /// system covers costs a single `fc-match` for the life of the process rather than one per
    /// measurement -- the bargain `families` strikes for a family that is not installed.
    probed: HashSet<char>,
    /// What `font_chain_data` last produced: the faces `TextPainter` registers with femtovg.
    pub(super) chain_data: Vec<FontFace>,
}

impl WorkerFonts {
    pub(super) fn new(chain: &[&str], files: &[PathBuf], restyles: Arc<AtomicU64>) -> Self {
        let ResolvedFonts { mut db, primary_family, loaded_paths, registered } = fonts::resolve_chain(chain, files);
        // Map once in fontdb, then register the same bytes with Parley.
        let chain_data = font_chain_data(&mut db);
        let mut font_context = FontContext::new();
        font_context.collection = Collection::new(CollectionOptions { shared: false, system_fonts: false });
        let mut worker = Self {
            db,
            font_context,
            layout_context: LayoutContext::new(),
            faces: HashMap::new(),
            charmaps: HashMap::new(),
            family_ids: HashSet::new(),
            restyles,
            blobs: HashMap::new(),
            family_names: Vec::new(),
            colour_faces: HashSet::new(),
            primary_family,
            families: HashMap::new(),
            loaded_paths,
            registered,
            probed: HashSet::new(),
            chain_data,
        };
        worker.register_faces();
        worker
    }

    /// The family name to shape `asked` under, resolving it on first sight (ADR-0144).
    ///
    /// A new family is loaded into the database the declared chain already filled, so that chain's
    /// CJK and emoji faces stay available as fallback behind it, and `generation` is bumped so the
    /// painter knows to register the new faces before drawing with them.
    ///
    /// A family nothing on the system answers resolves to the declared chain's own primary. That is
    /// what makes a typo draw the text in the wrong face rather than not at all.
    pub(super) fn family_for(
        &mut self,
        asked: Option<&Arc<str>>,
        generation: &AtomicU64,
        ensured: &Mutex<HashSet<Arc<str>>>,
    ) -> String {
        let Some(asked) = asked else {
            return self.primary_family.clone();
        };
        if !self.families.contains_key(asked) {
            // Config-supplied names, resolved and mistyped alike, fill this; `set_chain` is its
            // only other reset and production calls that once. Cleared with `ensure_family`'s
            // half, which would otherwise skip a family the worker has forgotten.
            if self.families.len() >= SHAPE_CACHE_CAPACITY {
                self.families.clear();
                ensured.lock().unwrap_or_else(PoisonError::into_inner).clear();
            }
            // Files and generic mappings: what shaping and SVG text read. Compared by value, so
            // a name mapped where it already was, or to nothing, changes nothing and owes no pass.
            let generics = |db: &fontdb::Database| {
                use fontdb::Family::{Cursive, Fantasy, Monospace, SansSerif, Serif};
                [Serif, SansSerif, Cursive, Fantasy, Monospace].map(|generic| db.family_name(&generic).to_owned())
            };
            let before = (self.loaded_paths.len(), generics(&self.db));
            let hit = fonts::load_chain(&mut self.db, &[&**asked], &mut self.loaded_paths, &self.registered);
            self.families.insert(Arc::clone(asked), hit);
            if (self.loaded_paths.len(), generics(&self.db)) != before {
                self.chain_data = font_chain_data(&mut self.db);
                self.register_faces();
                generation.fetch_add(1, Ordering::Release);
            }
        }
        self.families[asked].clone().unwrap_or_else(|| self.primary_family.clone())
    }

    /// Loads a face for a codepoint the chain drew as a box (ADR-0239). `true` when the database
    /// changed, which is the caller's cue to shape the same request again.
    ///
    /// A shell draws text it did not write -- notification bodies, MPRIS titles, window titles --
    /// so the codepoints it meets are not the ones its chain was chosen for.
    pub(super) fn cover(&mut self, ch: char, generation: &AtomicU64) -> bool {
        self.first_probe(ch) && fonts::covering_file(ch).is_some_and(|path| self.land(ch, path, generation))
    }

    /// Whether `ch` has not been looked up yet, marking it looked up.
    pub(super) fn first_probe(&mut self, ch: char) -> bool {
        if !self.probed.insert(ch) {
            return false;
        }
        // Bounded for `families`' reason: the text arriving here is not the shell's own.
        if self.probed.len() > SHAPE_CACHE_CAPACITY {
            self.probed.clear();
        }
        true
    }

    /// Forgets that `ch` was looked up, for a probe the queue had no room for.
    pub(super) fn unprobe(&mut self, ch: char) {
        self.probed.remove(&ch);
    }

    /// Loads `path`, the face fontconfig answered `ch` with. `true` when the database changed.
    pub(super) fn land(&mut self, ch: char, path: PathBuf, generation: &AtomicU64) -> bool {
        if !fonts::load_cover(&mut self.db, ch, path, &mut self.loaded_paths, &self.registered) {
            return false;
        }
        self.chain_data = font_chain_data(&mut self.db);
        self.register_faces();
        generation.fetch_add(1, Ordering::Release);
        true
    }

    fn register_faces(&mut self) {
        let mut joined = Vec::new();
        for face in &self.chain_data {
            let blob = self.blobs.entry(face.data.addr()).or_insert_with(|| {
                let blob = Blob::new(face.data.0.clone());
                for (family, fonts) in self.font_context.collection.register_fonts(blob.clone(), None) {
                    joined.push(family);
                    self.charmaps.extend(fonts.iter().map(|font| ((blob.id(), font.index()), font.charmap_index())));
                }
                blob
            });
            self.faces.insert((blob.id(), face.index), face.id);
            if has_colour(face) {
                self.colour_faces.insert(face.id);
            }
        }
        // Families from before this call: a new family's regular and bold arrive together.
        if joined.iter().any(|family| self.family_ids.contains(family)) {
            self.restyles.fetch_add(1, Ordering::Release);
        }
        self.family_ids.extend(joined);
        self.family_names.clear();
        for face in self.db.faces() {
            let colour = self.colour_faces.contains(&face.id);
            for (name, _) in &face.families {
                if !self.family_names.iter().any(|(known, _)| known == name) {
                    self.family_names.push((name.clone(), colour));
                }
            }
        }
    }
}

/// Measures `request`, and reports every codepoint the loaded faces had no glyph for so the worker
/// can go find faces for them (ADR-0239). All of them, not the first: one codepoint nothing on the
/// system covers would otherwise hide every box after it in the same string. The `bool` is a
/// cluster drawn without glyph 0 by a face lacking one of its characters (#133).
pub(super) fn shape(
    fonts: &mut WorkerFonts,
    primary_family: &str,
    request: &ShapeRequest,
    glyphs: bool,
) -> (ShapeResult, Vec<char>, bool) {
    if fonts.chain_data.is_empty() {
        return Default::default();
    }

    // Fontique has no system fallback when discovery is disabled. Give Parley the same loaded
    // chain, with the requested family first; a newly rescued face joins on the next shape.
    let family_list: Vec<_> = std::iter::once(primary_family)
        .chain(fonts.family_names.iter().map(|(name, _)| name.as_str()))
        .map(FontFamilyName::named)
        .collect();
    let mut builder = fonts.layout_context.ranged_builder(&mut fonts.font_context, &request.text, 1.0, false);
    builder.push_default(StyleProperty::FontFamily(family_list.as_slice().into()));
    builder.push_default(StyleProperty::FontSize(request.font_size));
    builder.push_default(StyleProperty::LineHeight(LineHeight::Absolute(request.line_height)));
    builder.push_default(StyleProperty::LetterSpacing(request.letter_spacing));
    builder.push_default(StyleProperty::FontWeight(FontWeight::new(request.font_weight)));
    builder.push_default(StyleProperty::FontStyle(if request.italic { FontStyle::Italic } else { FontStyle::Normal }));
    let variations: Vec<_> = request
        .variations
        .iter()
        .map(|(tag, value)| FontVariation::new(Tag::from_bytes(*tag), f32::from_bits(*value)))
        .collect();
    builder.push_default(StyleProperty::FontVariations(variations.as_slice().into()));
    // A word wider than the line breaks inside it. Not at width 0, the solver's min-content probe,
    // which CSS `break-word` keeps at the longest word rather than one character.
    if request.max_width.is_some_and(|width| width > 0.0) {
        builder.push_default(StyleProperty::OverflowWrap(OverflowWrap::BreakWord));
    }
    for run in &request.runs {
        let start = run.range.start.min(request.text.len());
        let end = run.range.end.min(request.text.len());
        if start >= end || !request.text.is_char_boundary(start) || !request.text.is_char_boundary(end) {
            continue;
        }
        if run.bold {
            builder.push(StyleProperty::FontWeight(FontWeight::BOLD), start..end);
        }
        if run.italic {
            builder.push(StyleProperty::FontStyle(FontStyle::Italic), start..end);
        }
    }
    // Parley takes the first family covering a cluster, whichever presentation it asks for
    // (linebender/parley#745). Reorder the families under each cluster that asks for one.
    let presented = presentations(&request.text);
    if !presented.is_empty() {
        // The node's own font stays ahead of the others of its kind.
        let first = fonts.family_names.iter().filter(|(name, _)| name == primary_family);
        let names: Vec<_> = first.chain(&fonts.family_names).collect();
        let families = |colour: bool| {
            let mut ordered = names.clone();
            ordered.sort_by_key(|(_, is)| *is != colour);
            ordered.into_iter().map(|(name, _)| FontFamilyName::named(name)).collect::<Vec<_>>()
        };
        let (text, colour) = (families(false), families(true));
        // The font a node names outranks a default: the config picked it for this very text.
        // One that is not installed left the chain's own first family here instead.
        let installed = |font| fonts.families.get(font).is_some_and(Option::is_some);
        let named = request.font.as_ref().is_some_and(installed).then(|| FontFamilyName::named(primary_family));
        let by_default: Vec<_> = named.into_iter().chain(colour.iter().cloned()).collect();
        for (range, presentation) in &presented {
            let list = match presentation {
                Presentation::Text => &text,
                Presentation::Colour => &colour,
                Presentation::ColourByDefault => &by_default,
            };
            builder.push(StyleProperty::FontFamily(list.as_slice().into()), range.clone());
        }
    }
    let mut layout: Layout<()> = builder.build(&request.text);
    layout.break_all_lines(request.max_width.map(|width| width + super::FIT_SLACK));

    let mut width = 0.0_f32;
    let mut line_ranges = Vec::new();
    let mut shaped = Vec::new();
    let mut coords: Vec<Box<[i16]>> = Vec::new();
    let mut strikes: Vec<(fontdb::ID, u32, f32)> = Vec::new();
    let mut missing = Vec::new();
    let mut partial = false;
    // ASCII holds no right-to-left character, so every paragraph of it is LTR.
    let bidi = (!request.text.is_ascii()).then(|| unicode_bidi::InitialInfo::new(&request.text, None));
    for line in layout.lines() {
        let mut source_range = line.text_range();
        source_range.end = source_range.end.min(request.text.len());
        source_range.start = source_range.start.min(source_range.end);
        let source = &request.text[source_range.clone()];
        let trimmed = source.trim_end_matches(char::is_whitespace);
        let end = source_range.start + trimmed.len();
        line_ranges.push(source_range.start..end);
        let metrics = line.metrics();
        // An empty line still reports the advance of a placeholder space that does not hang.
        let line_width = if trimmed.is_empty() { 0.0 } else { (metrics.advance - metrics.hanging_advance).max(0.0) };
        width = width.max(line_width);
        let mut placed = Vec::new();
        // Not `metrics.offset`, which right-aligns a right-to-left line in the wrap width: callers
        // place the line by `width`. The space it wrapped at hangs left of its words.
        let hanging = if layout.is_rtl() { metrics.hanging_advance } else { 0.0 };
        let mut pen = metrics.inline_min_coord - hanging;
        for run in line.runs() {
            let key = (run.font().data.id(), run.font().index);
            let face = fonts.faces.get(&key).copied();
            let charmap = fonts.charmaps.get(&key).and_then(|index| index.charmap(run.font().data.data()));
            let bits = || run.normalized_coords().iter().map(|c| c.to_bits());
            let instance = coords.iter().position(|at| at.iter().copied().eq(bits())).unwrap_or_else(|| {
                coords.push(bits().collect());
                coords.len() - 1
            }) as u32;
            if let Some(face) = face.filter(|face| !strikes.iter().any(|(seen, at, _)| (seen, *at) == (face, instance)))
            {
                strikes.push((face, instance, strike_centre(run.font_metrics())));
            }
            for cluster in run.visual_clusters() {
                let mut range = cluster.text_range();
                // A ligature's glyphs carry every character it joins: Parley hands them all to its
                // first cluster and none to the rest, whose bytes no glyph would otherwise cover.
                let mut next = cluster.next_logical();
                while let Some(joined) = next.filter(|_| cluster.is_ligature_start()) {
                    if !joined.is_ligature_continuation() {
                        break;
                    }
                    range.end = joined.text_range().end;
                    next = joined.next_logical();
                }
                range.end = range.end.min(request.text.len());
                range.start = range.start.min(range.end);
                // The shaper fakes a thin space or hides a ZWJ the face lacks, so no glyph 0 shows
                // that a face landing later takes the cluster.
                let text = request.text.get(range.clone()).unwrap_or_default();
                let lacks = |ch: &char| {
                    counts_toward_coverage(*ch)
                        && charmap.as_ref().is_some_and(|map| map.map(*ch).is_none_or(|glyph| glyph == 0))
                };
                partial |= !text.is_ascii() && text.chars().any(|ch| lacks(&ch));
                // So is one asking for colour in a plain face: a colour face landing later takes it.
                partial |= face.is_some_and(|face| !fonts.colour_faces.contains(&face))
                    && presented.iter().any(|(at, is)| *is != Presentation::Text && at.contains(&range.start));
                if cluster.glyphs().any(|glyph| glyph.id == 0) {
                    // A mark's box is the mark's, not its base's, which this face may well draw.
                    let known = missing.len();
                    missing.extend(text.chars().filter(lacks));
                    if missing.len() == known {
                        missing.extend(text.chars().next());
                    }
                }
                for glyph in cluster.glyphs() {
                    if glyphs && let Some(face) = face {
                        placed.push(Glyph {
                            face,
                            coords: instance,
                            id: glyph.id as u16,
                            x: pen + glyph.x,
                            y: glyph.y,
                            advance: glyph.advance,
                            start: range.start as u32,
                            end: range.end as u32,
                            rtl: run.is_rtl(),
                        });
                    }
                    pen += glyph.advance;
                }
            }
        }
        let rtl = bidi.as_ref().is_some_and(|bidi| {
            let mut paragraphs = bidi.paragraphs.iter();
            paragraphs
                .find(|paragraph| paragraph.range.contains(&source_range.start))
                .map_or_else(|| layout.is_rtl(), |paragraph| paragraph.level.is_rtl())
        });
        shaped.push(ShapedLine {
            rtl,
            width: line_width,
            baseline: metrics.baseline - metrics.block_min_coord,
            glyphs: placed.into_boxed_slice(),
        });
    }
    let result = ShapeResult {
        width,
        height: line_ranges.len() as f32 * request.line_height,
        line_ranges: line_ranges.into(),
        shaped: shaped.into(),
        coords: coords.into(),
        strikes: strikes.into(),
    };
    (result, missing, partial)
}

/// How far above the baseline a strike-through centres in a face with `font`'s metrics. A strikeout
/// at or below the baseline (0 in the Material Symbols fonts) is read as none, so the line sits at
/// half the ascent, where Parley puts it for a face with no OS/2 table.
fn strike_centre(font: &parley::layout::FontMetrics) -> f32 {
    match font.strikethrough_offset > 0.0 {
        true => font.strikethrough_offset - font.strikethrough_size / 2.0,
        false => font.ascent / 2.0,
    }
}

/// Whether Parley counts `ch` toward a face's coverage: not a control, line or paragraph separator,
/// or format character outside the Inherited script (`parley_engine` `contributes_to_shaping`), nor
/// VS15/16, which `CharCluster::fill` drops in emoji clusters. VS1-14 and ZWJ/ZWNJ count.
/// ponytail: Unicode 16's format characters, by hand; a newer one stays boxed. Upgrade: Parley's
/// own flag, once it is public.
fn counts_toward_coverage(ch: char) -> bool {
    !ch.is_control()
        && !matches!(ch, '\u{AD}' | '\u{600}'..='\u{605}' | '\u{61C}' | '\u{6DD}' | '\u{70F}' | '\u{890}'..='\u{891}'
            | '\u{8E2}' | '\u{180E}' | '\u{200B}' | '\u{200E}'..='\u{202E}' | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}' | '\u{FE0E}'..='\u{FE0F}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}' | '\u{110BD}'
            | '\u{110CD}' | '\u{13430}'..='\u{1343F}' | '\u{1BCA0}'..='\u{1BCA3}' | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0001}' | '\u{E0020}'..='\u{E007F}')
}

/// Every loaded face for FemtoVG (ADR-0211). Parley may choose a collection's second face,
/// a bold face, or a named family's face, so the painter receives all of them.
///
/// Maps rather than reads, or each reader would copy every font (ADR-0065). `make_shared_face_data`
/// rewrites every face sharing the path to `Source::SharedFile`. Parley receives that same mapping.
///
/// SAFETY: `make_shared_face_data` is `unsafe` because the font file is mmapped, and a file
/// rewritten or truncated in place changes under the mapping: that can fault (SIGBUS) or yield bad
/// glyphs. A private copy per font would defend against that, at the memory cost ADR-0065 measured.
/// Accepted.
///
/// A face whose mapping cannot be established is skipped rather than fatal, matching
/// `resolve_chain`'s own treatment of an entry it can't honor: losing the emoji font is a missing
/// glyph, not a dead shell.
fn font_chain_data(db: &mut fontdb::Database) -> Vec<FontFace> {
    // Collected first: `make_shared_face_data` needs `&mut db`, so nothing may be borrowing it.
    let ids: Vec<fontdb::ID> = db.faces().map(|face| face.id).collect();
    let mut data = Vec::with_capacity(ids.len());
    for id in ids {
        // SAFETY: mapping a font file the process does not own, as the doc comment above spells
        // out. A rewrite in place changes the bytes under the mapping.
        match unsafe { db.make_shared_face_data(id) } {
            Some((bytes, index)) => data.push(FontFace { data: FontData(bytes), index, id }),
            None => debug!(2; "font chain: face {id:?} could not be mapped, skipped"),
        }
    }
    data
}

#[cfg(test)]
mod tests {
    use super::super::tests::req;
    use super::super::*;
    use super::*;

    fn fixture_fonts(config: &str) -> Option<WorkerFonts> {
        let config = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(config);
        fonts::FONTCONFIG_FILE.set(Some(config));
        fonts::fc_match_available().then(|| WorkerFonts::new(&["Noto Sans"], &[], Arc::default()))
    }

    /// The family Fontique knows the face by, asked for by the short name fontconfig also lists, and by
    /// itself: its hyphen is where a fontconfig pattern's size starts.
    #[test]
    fn a_font_named_by_its_short_name_or_with_a_hyphen_shapes_the_text() {
        for name in ["Mantle Test NF", "Mantle-Test Symbols"] {
            let Some(mut fonts) = fixture_fonts("aliased/fonts.conf") else { return };
            let family = fonts.family_for(Some(&name.into()), &AtomicU64::new(0), &Mutex::default());
            let (result, ..) = shape(&mut fonts, &family, &req("A", 20.0), true);
            let face = fonts.db.face(result.shaped[0].glyphs[0].face).unwrap();
            assert!(fonts::face_path(face).ends_with("aliased/aliased.ttf"), "{name}: drawn in {:?}", face.families);
        }
    }

    /// Callers place a right-to-left row by its width, so its words start at 0 whatever it wrapped at.
    #[test]
    fn a_wrapped_right_to_left_rows_words_span_its_width() {
        let Some(mut fonts) = fixture_fonts("shots/fonts/fonts.conf") else { return };
        let request =
            ShapeRequest { max_width: Some(120.0), ..req("اول ثاني ثالث رابع خامس", 20.0) };
        let (result, ..) = shape(&mut fonts, "Noto Sans", &request, true);
        assert!(result.shaped.len() > 1);
        for (line, range) in result.shaped.iter().zip(result.line_ranges.iter()) {
            let words = || line.glyphs.iter().filter(|glyph| range.contains(&(glyph.start as usize)));
            let left = words().map(|glyph| glyph.x).fold(f32::MAX, f32::min);
            let right = words().map(|glyph| glyph.x + glyph.advance).fold(f32::MIN, f32::max);
            assert!(line.rtl && left.abs() < 0.1, "row {range:?} starts at {left}");
            assert!((right - line.width).abs() < 0.1, "{range:?} ends at {right}, not {}", line.width);
        }
    }

    #[test]
    fn a_ligature_continuation_does_not_add_advance_twice() {
        if !fonts::fc_lists("Noto Sans") {
            return;
        }
        let mut fonts = WorkerFonts::new(&["Noto Sans"], &[], Arc::default());
        let (result, ..) = shape(&mut fonts, "Noto Sans", &req("finished", 20.0), true);
        let glyphs = &result.shaped[0].glyphs;
        let fi = glyphs.iter().find(|glyph| glyph.start == 0).unwrap();
        let n = glyphs.iter().find(|glyph| glyph.start == 2).unwrap();
        assert!((n.x - (fi.x + fi.advance)).abs() < 1.0, "a ligature's zero-glyph continuation adds no pen advance");
        // Noto Sans's OS/2 strikeout: top 322 and thickness 50 per 1000 units above the baseline.
        let [(face, _, centre)] = *result.strikes else { panic!("one face: {:?}", result.strikes) };
        assert_eq!(face, fi.face);
        assert!((centre - (322.0 - 25.0) / 1000.0 * 20.0).abs() < 0.1, "strike centred at {centre}");
    }

    /// A `chain` that names the fixtures' own text and colour families.
    fn emoji_fonts(chain: &[&str]) -> WorkerFonts {
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
        fonts::FONTCONFIG_FILE.set(Some(fixtures.join("shots/fonts/fonts.conf")));
        let files = ["emoji/Text-2764-26A1.ttf", "emoji/Color.ttf", "colr/fire.ttf"].map(|file| fixtures.join(file));
        WorkerFonts::new(chain, &files, Arc::default())
    }

    /// Which clusters of `text` the colour font draws, in order.
    fn coloured(chain: &[&str], font: Option<&str>, text: &str) -> Vec<(String, bool)> {
        let mut fonts = emoji_fonts(chain);
        let request = ShapeRequest { font: font.map(Arc::from), ..req(text, 20.0) };
        let family = fonts.family_for(request.font.as_ref(), &AtomicU64::new(0), &Mutex::default());
        let (result, missing, _) = shape(&mut fonts, &family, &request, true);
        assert!(missing.is_empty(), "{text:?} drew a box for {missing:?}");
        let mut drawn: Vec<(String, bool)> = Vec::new();
        for glyph in &result.shaped[0].glyphs {
            let cluster = text[glyph.start as usize..glyph.end as usize].to_string();
            let colour = fonts.db.face(glyph.face).unwrap().families[0].0 == "Noto Color Emoji";
            if cluster != " " && drawn.last().is_none_or(|(last, _)| *last != cluster) {
                drawn.push((cluster, colour));
            }
        }
        drawn
    }

    const TEXT_FIRST: &[&str] = &["Noto Sans", "Noto Sans Symbols 2", "Noto Color Emoji"];
    const COLOUR_FIRST: &[&str] = &["Noto Color Emoji", "Noto Sans Symbols 2", "Noto Sans"];

    #[test]
    fn a_variation_selector_picks_the_colour_or_the_text_face_over_the_chains_order() {
        if !fonts::fc_match_available() {
            return;
        }
        let expect = |chain, font, text: &str, colour: bool| {
            for (cluster, drawn) in coloured(chain, font, text) {
                assert_eq!(drawn, colour, "{cluster:?} of {text:?} on {chain:?} with font {font:?}");
            }
        };
        expect(TEXT_FIRST, None, "❤\u{FE0F} ©\u{FE0F} ⚡\u{FE0F} 1\u{FE0F}\u{20E3} #\u{FE0F}\u{20E3}", true);
        expect(TEXT_FIRST, Some("Noto Sans Symbols 2"), "❤\u{FE0F}", true);
        expect(COLOUR_FIRST, None, "❤\u{FE0E} ©\u{FE0E} ⚡\u{FE0E}", false);
        let own = coloured(TEXT_FIRST, Some("Mantle Test COLR"), "🔥\u{FE0F}");
        assert_eq!(own, [("🔥\u{FE0F}".into(), false)], "the node's font is a colour one, so not Noto's");
        // Text by default: the chain's own order, as before.
        expect(TEXT_FIRST, None, "❤ © 1 # 11#1", false);
    }

    #[test]
    fn a_character_that_is_emoji_by_default_takes_the_colour_face_unless_the_node_names_another() {
        if !fonts::fc_match_available() {
            return;
        }
        assert_eq!(coloured(TEXT_FIRST, None, "1⚡1"), [("1".into(), false), ("⚡".into(), true), ("1".into(), false)]);
        assert_eq!(coloured(TEXT_FIRST, None, "❤\u{200D}🔥"), [("❤\u{200D}🔥".into(), true)], "one joined emoji");
        assert_eq!(
            coloured(TEXT_FIRST, Some("Noto Sans Symbols 2"), "⚡"),
            [("⚡".into(), false)],
            "the node's own font"
        );
        let symbols_first = &["Noto Sans Symbols 2", "Noto Color Emoji"];
        assert_eq!(coloured(symbols_first, Some("Not Installed"), "⚡"), [("⚡".into(), true)], "no such font");
        assert_eq!(coloured(TEXT_FIRST, Some("Noto Sans Symbols 2"), "😀"), [("😀".into(), true)], "which lacks this");
    }

    #[test]
    fn a_colour_request_drawn_plain_is_shaped_again_once_a_font_lands() {
        if !fonts::fc_match_available() {
            return;
        }
        let partial = |fonts: &mut WorkerFonts, text: &str| shape(fonts, "Noto Sans", &req(text, 20.0), true).2;
        let mut both = emoji_fonts(TEXT_FIRST);
        assert!(!partial(&mut both, "❤\u{FE0F} ❤"), "a colour face drew the one that asked");

        let text = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/emoji/Text-2764-26A1.ttf");
        let mut plain = WorkerFonts::new(&["Noto Sans", "Noto Sans Symbols 2"], &[text], Arc::default());
        assert!(partial(&mut plain, "❤\u{FE0F}"));
        assert!(partial(&mut plain, "⚡"), "colour by default");
        assert!(!partial(&mut plain, "❤\u{FE0E} ❤"), "neither asked for colour");
    }

    #[test]
    fn a_colour_emoji_leaves_the_line_where_its_text_glyph_had_it() {
        if !fonts::fc_match_available() {
            return;
        }
        let mut fonts = emoji_fonts(TEXT_FIRST);
        let mut line = |text: &str| {
            let (result, ..) = shape(&mut fonts, "Noto Sans", &req(text, 20.0), true);
            (result.shaped[0].baseline, result.height)
        };
        assert_eq!(line("M❤\u{FE0F}"), line("M"));
    }
}
