//! Vector leaves use the same fills, canvas state and subtree effects as box paint.
use super::shape::fill_paint;
use crate::geometry::LogicalRect;
use crate::layout::node::{Fill, StrokeCap, StrokeDash, StrokeJoin, TrimAxis, VectorPath};

use femtovg::{Canvas, LineCap, LineJoin, Paint, Path, Solidity, Verb, renderer::OpenGl};
use kurbo::common::solve_cubic;
use kurbo::{BezPath, CubicBez, Line, ParamCurve, ParamCurveArclen, PathEl, PathSeg, Point, Shape, Vec2};

pub(super) fn paint(canvas: &mut Canvas<OpenGl>, rect: LogicalRect, path_paint: &VectorPath, scale: f32) {
    let VectorPath {
        commands, fill, stroke, stroke_width, stroke_cap, stroke_join, taper, trim, trim_axis, shift, ..
    } = path_paint;
    if rect.is_empty() || commands.segments.is_empty() {
        return;
    }
    let holes = commands.segments.iter().filter(|segment| segment.begins).map(|segment| segment.hole);
    let path = femtovg_path(&commands.bez((rect.x + shift.0 * scale, rect.y + shift.1 * scale), scale), holes);
    if let Some(fill) = fill {
        canvas.fill_path(&path, &fill_paint(fill, rect));
    }
    if let Some(stroke) = stroke.as_ref().filter(|_| *stroke_width > 0.0) {
        let mut paint = fill_paint(stroke, rect);
        paint.set_line_width(*stroke_width * scale);
        paint.set_line_cap(match stroke_cap {
            StrokeCap::Butt => LineCap::Butt,
            StrokeCap::Round => LineCap::Round,
            StrokeCap::Square => LineCap::Square,
        });
        paint.set_line_join(match stroke_join {
            StrokeJoin::Miter => LineJoin::Miter,
            StrokeJoin::Round => LineJoin::Round,
            StrokeJoin::Bevel => LineJoin::Bevel,
        });
        let taper = (taper.0 * scale, taper.1 * scale);
        if trim.0 >= trim.1 {
            return;
        }
        let dash = Dashes::new(&path_paint.dash, scale);
        // The band is the node's box, which `shift` does not move.
        let edge = |t: f32| f64::from(rect.x + t * rect.width);
        let band = (*trim_axis == TrimAxis::X).then(|| (edge(trim.0), edge(trim.1)));
        let trim = if band.is_some() { (0.0, 1.0) } else { *trim };
        // One device pixel in path units, under the node's own `scale` as well as the buffer's.
        let px = 1.0 / f64::from(canvas.transform().average_scale());
        let runs = if trim != (0.0, 1.0) || band.is_some() || !dash.lengths.is_empty() {
            trimmed(&path, trim, band, &dash, px)
        } else if taper == (0.0, 0.0) {
            return canvas.stroke_path(&path, &paint);
        } else {
            runs(&path, px)
        };
        if taper == (0.0, 0.0) {
            let mut cut = Path::new();
            runs.into_iter().for_each(|run| append_run(&mut cut, run.parts));
            canvas.stroke_path(&cut, &paint);
        } else {
            let opaque = match stroke {
                Fill::Color(color) => color.a >= 1.0,
                Fill::Gradient(gradient) => gradient.stops.iter().all(|(_, color)| color.a >= 1.0),
            };
            // Translucent, two draws darken where a cap on a ramp overlaps the next dash. Under 2 device
            // pixels the stroker fades by width where a fill's fringes add up: 6 times as bright at 0.5.
            let split = opaque && f64::from(paint.line_width()) >= 2.0 * px;
            let (plain, outline) = tapered(runs, &paint, taper, px, split);
            canvas.stroke_path(&plain, &paint);
            canvas.fill_path(&outline, &paint);
        }
    }
}

/// One continuous stroke: a subpath, what a trim leaves of it, or one dash of that.
struct Run {
    parts: Vec<PathSeg>,
    /// Length of the trimmed subpath before and after this run, which places it on the tapers.
    /// Infinite on a closed subpath kept whole, which has no ends.
    before: f64,
    after: f64,
}

/// Whether a subpath from `first` to `last` is closed: femtovg's own test, `px` path units a device pixel.
fn closes(first: Point, last: Point, px: f64) -> bool {
    first.distance(last) < 0.01 * px
}

/// `path`'s subpaths, each a whole run.
fn runs(path: &Path, px: f64) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    for (segment, begins) in segments(path) {
        match runs.last_mut() {
            Some(run) if !begins => run.parts.push(segment),
            _ => runs.push(Run { parts: vec![segment], before: 0.0, after: 0.0 }),
        }
    }
    for run in &mut runs {
        if closes(run.parts[0].start(), run.parts[run.parts.len() - 1].end(), px) {
            (run.before, run.after) = (f64::INFINITY, f64::INFINITY);
        }
    }
    runs
}

/// The runs to stroke as they are, and the outline of the others stroked as `paint` says, narrowing
/// to one device pixel, `px` path units, over `taper` at the ends of the stroke they were cut from.
/// The first are those with no ends and, to `split` the stroke, those no ramp reaches.
// ponytail: linear ramps only; an eased or arbitrary width profile would take knots here.
fn tapered(runs: Vec<Run>, paint: &Paint, (start, end): (f32, f32), px: f64, split: bool) -> (Path, Path) {
    // ponytail: detail stops growing past 64x magnification, bounding flattening and arc steps
    // under nested `scale`; a closer zoom would need tolerances from the visible part alone.
    let px = px.max(1.0 / 64.0);
    let (start, end) = (f64::from(start), f64::from(end));
    let (mut plain, mut outline) = (Path::new(), Path::new());
    for Run { parts, before, after } in runs {
        let first = parts[0].start();
        if before == f64::INFINITY || split && before >= start && after >= end {
            append_run(&mut plain, parts);
            continue;
        }
        let mut points = vec![first];
        for segment in &parts {
            kurbo::flatten(segment.path_elements(0.1 * px), 0.1 * px, |el| {
                if let PathEl::LineTo(p) = el {
                    points.push(p);
                }
            });
        }
        let length: f64 = points.windows(2).map(|w| w[0].distance(w[1])).sum();
        let ramp = |d: f64, over: f64| if over > 0.0 { d / over } else { f64::INFINITY };
        let full = f64::from(paint.line_width()) / 2.0;
        // Ends 1 px wide: femtovg's antialiasing fringe insets a fill by half a pixel, and on a
        // thinner sliver the inset crosses the far edge and paints a spike past the tip. Linear
        // from there, so the width between samples is what a sample there would have.
        let tip = full.min(0.5 * px);
        let half = |at: f64| tip + (full - tip) * ramp(before + at, start).min(ramp(after + length - at, end)).min(1.0);
        // Where the width's slope changes: where overlapping ramps cross, or else each ramp's end.
        let whole = before + length + after;
        let knots = if start + end >= whole {
            vec![whole * start / (start + end) - before]
        } else {
            vec![start - before, length + after - end]
        };
        let mut samples = vec![(first, half(0.0))];
        let mut walked = 0.0;
        for w in points.windows(2) {
            let edge = w[0].distance(w[1]);
            let inside = knots.iter().filter(|&&k| k > walked && k < walked + edge);
            samples.extend(inside.map(|&k| (w[0].lerp(w[1], (k - walked) / edge), half(k))));
            walked += edge;
            samples.push((w[1], half(walked)));
        }
        // femtovg's own merge distance: a shorter edge, a repeated point or a knot a rounding error
        // from a vertex, has no reliable direction. The wider of two merged keeps a ramp shorter
        // than that from tapering the whole edge after it.
        samples.dedup_by(|b, a| {
            let merge = a.0.distance(b.0) < 0.01 * px;
            if merge {
                a.1 = a.1.max(b.1);
            }
            merge
        });
        let dirs: Vec<Vec2> = samples.windows(2).map(|w| (w[1].0 - w[0].0).normalize()).collect();
        let Some(&last) = dirs.last() else { continue };
        let side = |sign: f64| {
            let mut out: Vec<Point> = Vec::new();
            // The last sample with a point on this side; a bend turns from the edge that left it.
            let mut kept = 0;
            for (i, &(p, h)) in samples.iter().enumerate() {
                let b = dirs.get(i).copied().unwrap_or(last);
                // The end is square to its own edge, where the cap starts, whatever turn still waits.
                let a = if i + 1 < samples.len() { dirs[kept] } else { b };
                let (na, nb) = (a.turn_90() * sign * h, b.turn_90() * sign * h);
                // An exact reversal turns one way: one side takes the join, the other the centre.
                let cross = if a.cross(b) == 0.0 && a.dot(b) < 0.0 { f64::MIN_POSITIVE } else { a.cross(b) };
                let turn = cross * sign;
                // Half-angle terms, |a + b| = 2cos(θ/2) and |a - b| = 2sin(θ/2): 1 + a·b cancels
                // to rounding noise on a reversal off the axes, where |a + b| is plainly near 0.
                let (sum, diff) = ((a + b).hypot(), (a - b).hypot());
                let miter = || p + (na + nb) * (2.0 / (sum * sum));
                // Inside a bend the offsets meet h * tan(θ/2) short of the vertex. Past half an
                // edge that crosses the next bend's, so a tighter bend goes through the centre,
                // which NonZero fills as the union of both sides.
                let edges = || p.distance(samples[kept].0).min(p.distance(samples[i + 1].0));
                let roomy = turn > 0.0 && 2.0 * h * diff <= edges() * sum;
                // femtovg insets a fill's vertices along their miters, and the centre point doubles
                // back: it moves 1/diff px, up to 12, past the inner edge once the offsets are under
                // a pixel apart. So a turn that small, unless a miter fits at its own sample, only
                // starts the next edge's offset, at the first sample where that lies ahead of the last
                // point. Turns before then add up.
                // ponytail: a ramp's end sample can wait too, losing 0.14 px² on a 5 px arc in 1.2 px
                // edges, and a sharper bend within a pixel of the end can still leave a speck; exact
                // offsets would need a boolean union of the edges' quads.
                if turn > 0.0 && (!roomy || kept + 1 < i) && h * diff < px && a.dot(b) > 0.0 {
                    if (p + nb - out[out.len() - 1]).dot(b) > 0.01 * px {
                        out.push(p + nb);
                        kept = i;
                    }
                    continue;
                }
                kept = i;
                if roomy {
                    out.push(miter());
                    continue;
                }
                out.push(p + na);
                if turn > 0.0 {
                    out.push(p);
                } else if turn < 0.0 {
                    match paint.line_join() {
                        LineJoin::Round => arc(&mut out, p, na, cross.atan2(a.dot(b)), px),
                        LineJoin::Miter if 2.0 <= f64::from(paint.miter_limit()) * sum => out.push(miter()),
                        LineJoin::Miter | LineJoin::Bevel => {}
                    }
                }
                if turn != 0.0 {
                    out.push(p + nb);
                }
            }
            out
        };
        let mut ring = side(1.0);
        let (p, h) = samples[samples.len() - 1];
        cap(&mut ring, paint.line_cap_end(), p, last.turn_90() * h, px);
        ring.extend(side(-1.0).into_iter().rev());
        cap(&mut ring, paint.line_cap_start(), first, -dirs[0].turn_90() * samples[0].1, px);
        let p = |p: Point| (p.x as f32, p.y as f32);
        let (x, y) = p(ring[0]);
        outline.move_to(x, y);
        for (x, y) in ring[1..].iter().map(|&point| p(point)) {
            outline.line_to(x, y);
        }
        outline.close();
    }
    (plain, outline)
}

/// Points strictly between `centre + from` and its rotation by `sweep` radians, on that circle.
fn arc(out: &mut Vec<Point>, centre: Point, from: Vec2, sweep: f64, px: f64) {
    // A chord's sag is radius * (step / 2)^2 / 2: at most 1/8 px with steps 1/sqrt(radius) radians.
    let steps = (sweep.abs() * (from.length() / px).sqrt()).ceil().max(1.0);
    for k in 1..steps as usize {
        out.push(centre + Vec2::from_angle(from.angle() + sweep * k as f64 / steps) * from.length());
    }
}

/// Finishes an end at `p` from `p + across` to `p - across`, around the side away from the stroke.
fn cap(out: &mut Vec<Point>, cap: LineCap, p: Point, across: Vec2, px: f64) {
    let ahead = -across.turn_90();
    match cap {
        LineCap::Butt => {}
        LineCap::Round => arc(out, p, across, -std::f64::consts::PI, px),
        LineCap::Square => out.extend([p + across + ahead, p - across + ahead]),
    }
}

/// A [`StrokeDash`] in buffer pixels; no lengths strokes solid.
pub(super) struct Dashes {
    pub(super) lengths: Vec<f64>,
    pub(super) offset: f64,
}

impl Dashes {
    pub(super) fn new(dash: &StrokeDash, scale: f32) -> Self {
        let px = |length: f32| f64::from(length * scale);
        Self { lengths: dash.lengths.iter().copied().map(px).collect(), offset: px(dash.offset) }
    }
}

/// `bez` for femtovg, each subpath a hole as `holes` says in turn, so winding never decides one.
pub(super) fn femtovg_path(bez: &BezPath, mut holes: impl Iterator<Item = bool>) -> Path {
    let p = |p: Point| (p.x as f32, p.y as f32);
    let mut path = Path::new();
    let mut pen = (0.0, 0.0);
    for element in bez.elements() {
        match *element {
            PathEl::MoveTo(to) => {
                let (x, y) = p(to);
                path.move_to(x, y);
                path.solidity(if holes.next() == Some(true) { Solidity::Hole } else { Solidity::Solid });
            }
            PathEl::LineTo(to) => {
                let (x, y) = p(to);
                path.line_to(x, y);
            }
            // femtovg halves a zero-length curve to its depth limit, 2047 calls, and draws nothing.
            PathEl::QuadTo(c, to) if [p(c), p(to)] == [pen; 2] => {}
            PathEl::CurveTo(c1, c2, to) if [p(c1), p(c2), p(to)] == [pen; 3] => {}
            PathEl::QuadTo(c, to) => {
                let ((cx, cy), (x, y)) = (p(c), p(to));
                path.quad_to(cx, cy, x, y);
            }
            PathEl::CurveTo(c1, c2, to) => {
                let ((ax, ay), (bx, by), (x, y)) = (p(c1), p(c2), p(to));
                path.bezier_to(ax, ay, bx, by, x, y);
            }
            PathEl::ClosePath => path.close(),
        }
        // femtovg's pen: `close` does not move it back to the subpath's start.
        if let Some(end) = element.end_point() {
            pen = p(end);
        }
    }
    path
}

/// `path`'s segments as kurbo's, each with whether it begins its subpath.
fn segments(path: &Path) -> Vec<(PathSeg, bool)> {
    let point = |x: f32, y: f32| Point::new(x.into(), y.into());
    let mut segments = Vec::new();
    let (mut pen, mut first, mut begins) = (Point::ZERO, Point::ZERO, false);
    for verb in path.verbs() {
        let segment = match verb {
            Verb::MoveTo(x, y) => {
                (pen, first, begins) = (point(x, y), point(x, y), true);
                continue;
            }
            Verb::LineTo(x, y) => PathSeg::Line(Line::new(pen, point(x, y))),
            Verb::BezierTo(ax, ay, bx, by, x, y) => {
                PathSeg::Cubic(CubicBez::new(pen, point(ax, ay), point(bx, by), point(x, y)))
            }
            Verb::Close => PathSeg::Line(Line::new(pen, first)),
            Verb::Solid | Verb::Hole => continue,
        };
        segments.push((segment, begins));
        (pen, begins) = (segment.end(), false);
    }
    segments
}

/// Appends `part`, continuing the current subpath unless it starts elsewhere.
fn append(out: &mut Path, part: PathSeg, continues: bool) {
    let p = |p: Point| (p.x as f32, p.y as f32);
    if !continues {
        let (x, y) = p(part.start());
        out.move_to(x, y);
    }
    if let PathSeg::Cubic(c) = part {
        let ((ax, ay), (bx, by), (x, y)) = (p(c.p1), p(c.p2), p(c.p3));
        out.bezier_to(ax, ay, bx, by, x, y);
    } else {
        let (x, y) = p(part.end());
        out.line_to(x, y);
    }
}

/// Appends `parts` as one subpath, less a sliver at either end: a cut on a vertex can round to just
/// past it, and femtovg draws no cap on an edge too short to have a direction.
fn append_run(out: &mut Path, mut parts: Vec<PathSeg>) {
    let sliver = |part: &PathSeg| part.start().distance(part.end()) < EPS && part.arclen(ACCURACY) < EPS;
    if parts.len() > 1 && sliver(&parts[parts.len() - 1]) {
        parts.pop();
    }
    if parts.len() > 1 && sliver(&parts[0]) {
        parts.remove(0);
    }
    for (i, part) in parts.into_iter().enumerate() {
        append(out, part, i > 0);
    }
}

/// Arc-length tolerance in pixels.
const ACCURACY: f64 = 0.01;
/// Lengths along a path this close, in pixels, are one place: a piece that starts there continues
/// the last, as across a vertex or a zero gap. Only rounding error parts them.
const SAME: f64 = 1e-6;

/// [`segments`] with each one's length.
fn measured(path: &Path) -> Vec<(PathSeg, bool, f64)> {
    segments(path).into_iter().map(|(s, begins)| (s, begins, s.arclen(ACCURACY))).collect()
}

/// Past this many dashes a stroke or border goes solid.
/// ponytail: a dasher on the GPU would lift it.
pub(super) const MAX_DASHES: f64 = 65536.0;

/// Whether `dash` would cut `segments` into so many dashes that the stroke goes solid.
fn over_budget(segments: &[(PathSeg, bool, f64)], dash: &Dashes) -> bool {
    let period: f64 = dash.lengths.iter().sum();
    let dashes = dash.lengths.as_chunks::<2>().0.iter().filter(|[on, _]| *on > 0.0).count() as f64;
    if dashes == 0.0 {
        return false;
    }
    // A subpath holds at most its length in whole periods and a part period at either end.
    let mut budget = 0.0;
    for (_, begins, length) in segments {
        budget += if *begins { 2.0 * dashes } else { 0.0 } + length / period * dashes;
    }
    budget > MAX_DASHES
}

/// A dash, or a whole kept stretch when solid, before it is placed in its stretch.
struct Piece {
    /// Where it lies along the path.
    start: f64,
    end: f64,
    /// Its stretch, by index.
    stretch: usize,
    parts: Vec<PathSeg>,
}

/// The part of `path` from `start` to `end` of its whole length, closing segments included, and
/// inside the x `band` if there is one, cut into `dash`'s dashes laid from each subpath's start. A
/// dash across a closed subpath's start is one dash, as is a subpath kept whole, which ends where
/// it began and femtovg strokes as closed.
fn trimmed(path: &Path, (start, end): (f32, f32), band: Option<(f64, f64)>, dash: &Dashes, px: f64) -> Vec<Run> {
    let segments = measured(path);
    let total: f64 = segments.iter().map(|s| s.2).sum();
    let period: f64 = dash.lengths.iter().sum();
    if dash.lengths.as_chunks::<2>().0.iter().all(|[on, _]| *on == 0.0) && !dash.lengths.is_empty() {
        return Vec::new();
    }
    let pattern = if over_budget(&segments, dash) { &[][..] } else { &dash.lengths[..] };
    let (from, to) = (f64::from(start) * total, f64::from(end) * total);
    let mut out = Vec::new();
    // The stretches of the subpath the trim keeps, each its start and end along the path.
    let mut kept: Vec<(f64, f64)> = Vec::new();
    let mut dashes: Vec<Piece> = Vec::new();
    // Where this segment and its subpath begin, along the path and as points, and the pen.
    let (mut at, mut subpath, mut first, mut pen) = (0.0, 0.0, Point::ZERO, Point::ZERO);
    for (segment, begins, length) in segments {
        if begins {
            flush(&mut out, &mut dashes, &mut kept, closes(first, pen, px), (subpath, at));
            (subpath, first) = (at, segment.start());
        }
        pen = segment.end();
        // A zero-length segment would break the stroke's join across it.
        if length == 0.0 {
            continue;
        }
        let mut keep = |a: f64, b: f64| {
            if a >= b {
                return;
            }
            match kept.last_mut() {
                Some(last) if a - last.1 < SAME => last.1 = b,
                _ => kept.push((a, b)),
            }
            let mut piece = |p: f64, q: f64| {
                if p < q {
                    let part =
                        segment.subsegment(segment.inv_arclen(p - at, ACCURACY)..segment.inv_arclen(q - at, ACCURACY));
                    match dashes.last_mut() {
                        Some(last) if p - last.end < SAME => {
                            last.end = q;
                            last.parts.push(part);
                        }
                        _ => dashes.push(Piece { start: p, end: q, stretch: kept.len() - 1, parts: vec![part] }),
                    }
                }
            };
            if pattern.is_empty() {
                piece(a, b);
                return;
            }
            // Each period from the one holding `a`, its dashes clipped to `[a, b]`.
            let mut base = a - (a - subpath + dash.offset).rem_euclid(period);
            while base < b {
                let mut dash_start = base;
                for [on, off] in pattern.as_chunks::<2>().0 {
                    piece(a.max(dash_start), b.min(dash_start + on));
                    dash_start += on + off;
                }
                base += period;
            }
        };
        if let Some(band) = band {
            // A segment's own ends are exact, so a stretch runs on into the next one.
            let along = |t: f64| match t {
                0.0 => at,
                1.0 => at + length,
                _ => at + segment.subsegment(0.0..t).arclen(ACCURACY).min(length),
            };
            inside(segment, band).for_each(|(t, u)| keep(along(t), along(u)));
        } else {
            keep(from.max(at), to.min(at + length));
        }
        at += length;
    }
    flush(&mut out, &mut dashes, &mut kept, closes(first, pen, px), (subpath, at));
    out
}

/// Moves a subpath's `dashes` to `out`, each its own run placed in its stretch of `kept`. On a
/// `closed` subpath the last dash and stretch join the first when they meet across the start `span.0`.
fn flush(out: &mut Vec<Run>, dashes: &mut Vec<Piece>, kept: &mut Vec<(f64, f64)>, closed: bool, span: (f64, f64)) {
    let meet = |from: f64, to: f64| closed && (from - span.0).abs() < SAME && (span.1 - to).abs() < SAME;
    let (Some(&head), Some(&tail)) = (kept.first(), kept.last()) else { return };
    let around = meet(head.0, tail.1);
    let begun = out.len();
    let seam = dashes.len() > 1 && meet(dashes[0].start, dashes[dashes.len() - 1].end);
    let last = kept.len() - 1;
    for Piece { start, end, stretch, parts } in dashes.drain(..) {
        let (mut before, mut after) = (start - kept[stretch].0, kept[stretch].1 - end);
        if around && last == 0 {
            (before, after) = (f64::INFINITY, f64::INFINITY);
        } else if around && stretch == 0 {
            before += tail.1 - tail.0;
        } else if around && stretch == last {
            after += head.1 - head.0;
        }
        out.push(Run { parts, before, after });
    }
    if seam && let Some(run) = out.pop() {
        out[begun].parts.splice(0..0, run.parts);
        out[begun].before = run.before;
    }
    kept.clear();
}

/// Pixels, past an f32 ulp (6e-5 at x = 1000) and far under a visible length. `inside` widens the
/// band by it, so an edge the band and the path round apart still matches; `append_run` takes a
/// shorter end segment for the rounding of a cut on a vertex.
const EPS: f64 = 1e-3;

/// The parameter ranges of `segment` with `lo <= x <= hi`, cut where its x crosses an edge.
fn inside(segment: PathSeg, (lo, hi): (f64, f64)) -> impl Iterator<Item = (f64, f64)> {
    let c = segment.to_cubic();
    let (p0, p1, p2, p3) = (c.p0.x, c.p1.x, c.p2.x, c.p3.x);
    // x(t) - edge as a power basis polynomial.
    // A line's cubic form has float-noise c3/c2 that wrecks the solver; its polynomial is linear.
    let (c3, c2, c1) = match segment {
        PathSeg::Line(_) => (0.0, 0.0, p3 - p0),
        _ => (p3 - p0 + 3.0 * (p1 - p2), 3.0 * (p0 - 2.0 * p1 + p2), 3.0 * (p1 - p0)),
    };
    // Cut points: both ends and at most three crossings per edge.
    let mut cuts = [0.0; 8];
    let mut n = 1;
    for edge in [lo, hi] {
        for t in solve_cubic(p0 - edge, c1, c2, c3) {
            if t > 0.0 && t < 1.0 {
                cuts[n] = t;
                n += 1;
            }
        }
    }
    cuts[n] = 1.0;
    n += 1;
    cuts[..n].sort_by(f64::total_cmp);
    (1..n).map(move |i| (cuts[i - 1], cuts[i])).filter(move |&(t, u)| {
        let mid = segment.eval((t + u) / 2.0).x;
        t < u && mid >= lo - EPS && mid <= hi + EPS
    })
}

#[cfg(test)]
mod tests {
    use super::super::paint_tree;
    use super::super::tests::{paint_points, test_painter};
    use super::*;
    use crate::image::ImageCache;
    use crate::layout::paint::tests::resolved_surface;
    use crate::layout::scene::LogicalSize;
    use mlua::Lua;

    const SOLID: Dashes = Dashes { lengths: Vec::new(), offset: 0.0 };

    /// A taper only narrows a stroke, and only on its ramps. Neither copy's antialiasing is exact,
    /// so a rim pixel may gain or lose up to 200 of 255. The worst gains 148: a dash cap covers 68 of
    /// it, the stroker draws 0 and the fill 148. The specks gain up to 255. A pixel with nothing lit
    /// in the plain copy's 3x3 around it may gain none.
    #[test]
    fn a_taper_lights_nothing_the_plain_stroke_leaves_dark_and_thins_only_its_ramps() {
        const SIDE: usize = 160;
        let (_instance, mut painter) = test_painter(SIDE as u32, SIDE as u32).expect("headless EGL required");
        let lua = Lua::new();
        let mut shot = |style: &str, commands: &str, scale: u32| {
            let src = format!(
                r##"return panel {{ id='bar',width=160,height=160,background='#000000',child=rect {{ width=160,height=160,scale={scale},origin={{x=0,y=0}},children={{
                path {{ width=80,height=34,stroke='#ffffff',stroke_cap='round',stroke_join='round',{style},commands={{{commands}}} }} }} }} }}"##
            );
            let root = resolved_surface(&lua, &src, LogicalSize { width: SIDE as f32, height: SIDE as f32 });
            paint_tree(&mut painter, &mut ImageCache::new(), &root, 1.0);
            let image = painter.canvas_mut().screenshot().expect("screenshot reads back the pbuffer");
            image.pixels().map(|p| p.r).collect::<Vec<_>>()
        };
        let cubic =
            |c: [f64; 6]| format!("{{op='C',points={{{},{},{},{},{},{}}}}},", c[0], c[1], c[2], c[3], c[4], c[5]);
        // A slightly uneven circle through 17 points, as Catmull-Rom cubics.
        let at = |i: i32| {
            let a = (-90.0 + 22.5 * f64::from(i.clamp(0, 16))).to_radians();
            let r = 10.5 + 0.45 * (0.7 * (2.0 * a + 1.3).sin() + 0.3 * (3.0 * a + 4.1).sin());
            Point::new(17.0, 17.0) + Vec2::from_angle(a) * r
        };
        let mut ring = format!("{{op='M',points={{{},{}}}}},", at(0).x, at(0).y);
        for i in 0..16 {
            let (a, b) = (at(i) + (at(i + 1) - at(i - 1)) / 6.0, at(i + 1) - (at(i + 2) - at(i)) / 6.0);
            ring += &cubic([a.x, a.y, b.x, b.y, at(i + 1).x, at(i + 1).y]);
        }
        let mut wave = "{op='M',points={4,15}},".to_owned();
        for i in 0..12 {
            let (x, y) = (4.0 + 6.0 * f64::from(i), if i % 2 == 0 { 14.0 } else { 16.0 });
            wave += &cubic([x + 2.0, y, x + 4.0, y, x + 6.0, 15.0]);
        }
        let k = 5.523;
        let circle = "{op='M',points={40,5}},".to_owned()
            + &cubic([40.0 + k, 5.0, 50.0, 15.0 - k, 50.0, 15.0])
            + &cubic([50.0, 15.0 + k, 40.0 + k, 25.0, 40.0, 25.0])
            + &cubic([40.0 - k, 25.0, 30.0, 15.0 + k, 30.0, 15.0])
            + &cubic([30.0, 15.0 - k, 40.0 - k, 5.0, 40.0, 5.0]);
        let arc = "{op='A',points={17,17,10.5,-90,360}}";
        let (ends, start) = ("taper_start=4,taper_end=7", "taper_start=1.5");
        let trim = |a: f64, b: f64| format!("stroke_width=2.6,trim_start={a},trim_end={b}");
        let dash = "stroke_dash={6.5,1.7,2.4,2.3,8.5,1.5,3.2,2.8,5,1.9}";
        // Each path, its style, taper and scale, and the x its end ramp stays right of, if it has one.
        let mut cases = vec![(ring.clone(), trim(0.3, 0.8), ends.to_owned(), 4, 0.0)];
        for (path, scale) in [(&wave, 1), (&circle, 1), (&circle, 2)] {
            cases.push((path.clone(), format!("stroke_width=2,{dash}"), start.to_owned(), scale, 0.0));
        }
        for i in 0..8 {
            for j in i + 1..=9 {
                let trim = trim(f64::from(i) / 8.7, (f64::from(j) / 8.7).min(1.0));
                for (path, scale) in [(arc, 1), (arc, 4), (&ring, 1)] {
                    cases.push((path.to_owned(), trim.clone(), ends.to_owned(), scale, 0.0));
                }
            }
        }
        // 10 px straight in, a kink, then 40 px bending back by `back`, all in edges of `step`.
        for (width, step, kink, back) in [(12.0, 0.5, 0.15, 0.0), (2.6, 0.25, 0.7, 40.0 / 60.0)] {
            let mut at = Point::new(8.0, 8.0);
            let mut leg = "{op='M',points={8,8}},".to_owned();
            for i in 0..(50.0 / step) as i32 {
                let along = f64::from(i) * step - 10.0;
                at += Vec2::from_angle(if along < 0.0 { 0.0 } else { kink - back * along / 40.0 }) * step;
                leg += &format!("{{op='L',points={{{},{}}}}},", at.x, at.y);
            }
            let clear = at.x - 8.0 - width / 2.0 - 2.0;
            cases.push((leg, format!("stroke_width={width}"), "taper_end=8".to_owned(), 1, clear));
        }
        // An end moving from 0.25 px before a 60 degree corner, 40 of 60 px along, to 2 px past it.
        let corner = "{op='M',points={8,8}},{op='L',points={48,8}},{op='L',points={58,25.3205}}";
        for (width, taper) in [(4, 3.0), (8, 6.0)] {
            for step in 0..16 {
                let end = (39.75 + 0.15 * f64::from(step)) / 60.0;
                let style = format!("stroke_width={width},trim_end={end}");
                cases.push((corner.to_owned(), style, format!("taper_end={taper}"), 1, 48.0 - taper - 2.0));
            }
        }
        // Dashes cut from one taper: long ramps take in several, and those before the end's keep their
        // width. Both paths run 72 px along x, so the ramp starts near x = 41 of the 61 left.
        let line = "{op='M',points={4,15}},{op='L',points={76,15}}".to_owned();
        for (path, clear) in [(&line, 38.0), (&wave, 38.0), (&circle, 0.0)] {
            for (scale, end) in [(1, 0.8), (1, 0.83), (2, 0.8)] {
                let style = format!("{dash},stroke_width=4,trim_end={end}");
                let clear = if scale == 1 { clear } else { 2.0 * clear };
                cases.push((path.clone(), style.clone(), "taper_end=20".to_owned(), scale, clear));
                cases.push((
                    path.clone(),
                    format!("{style},trim_start=0.1"),
                    "taper_start=12,taper_end=20".to_owned(),
                    scale,
                    0.0,
                ));
            }
        }
        for (path, style, taper, scale, clear) in cases {
            let plain = shot(&style, &path, scale);
            let tapered = shot(&format!("{style},{taper}"), &path, scale);
            let wrong = |&i: &usize| {
                let around = [i - SIDE, i, i + SIDE].map(|i| plain[i - 1..=i + 1].iter().any(|&p| p > 0));
                tapered[i].saturating_sub(plain[i]) > if around.contains(&true) { 200 } else { 0 }
                    || (i % SIDE) as f64 + 1.0 < clear && plain[i].saturating_sub(tapered[i]) > 200
            };
            let wrong: Vec<_> = (SIDE + 1..SIDE * (SIDE - 1) - 1)
                .filter(wrong)
                .map(|i| (i % SIDE, i / SIDE, plain[i], tapered[i]))
                .collect();
            // A taper long enough to see takes whole pixels off both sides of a 4 px stroke's end.
            if style.contains("stroke_dash") && style.contains("trim_end") {
                let thinned = plain.iter().zip(&tapered).filter(|(p, t)| p.saturating_sub(**t) > 200).count();
                assert!(thinned >= 8, "{style},{taper} at {scale}x thins {thinned} pixels: {path}");
            }
            assert!(wrong.is_empty(), "{style},{taper} at {scale}x, x, y, plain, tapered: {wrong:?}: {path}");
        }
    }

    #[test]
    fn path_chart_strokes_and_curves_render() {
        let src = r##"path { width=64,height=64,stroke='#00ff00',stroke_width=4,commands={
            {op='M',points={8,48}},{op='L',points={24,48}},
            {op='Q',points={32,48,32,32}}, {op='C',points={32,16,48,16,56,16}}
        }}"##;
        let px = paint_points(src, &[(16, 48), (48, 17), (8, 8)]).expect("headless EGL required");
        assert!(px[0].1 > 240 && px[0].3 > 240, "{px:?}");
        assert!(px[1].1 > 200 && px[1].3 > 200, "{px:?}");
        assert_eq!(px[2].3, 0);
    }

    #[test]
    fn strokes_take_caps_and_joins() {
        // Width 8, from (16,48) up to a corner at (16,16): (12,12) is inside a miter's square
        // corner only, (14,50) inside a round or square cap, (12,51) inside a square cap only.
        for (style, expect) in [
            ("", [255, 0, 0]),
            ("stroke_cap='round',stroke_join='round',", [0, 255, 0]),
            ("stroke_cap='square',stroke_join='bevel',", [0, 255, 255]),
        ] {
            let src = format!(
                r##"path {{ width=64,height=64,stroke='#ffffff',stroke_width=8,{style}commands={{
                {{op='M',points={{16,48}}}},{{op='L',points={{16,16}}}},{{op='L',points={{48,16}}}}
            }} }}"##
            );
            let px = paint_points(&src, &[(12, 12), (14, 50), (12, 51)]).expect("headless EGL required");
            assert_eq!([px[0].3, px[1].3, px[2].3], expect, "{style}: {px:?}");
            // Tapered over its last 8 px, either way round, the far end at (48,16) narrows to a
            // point while the corner and the near end keep their join and cap.
            for (taper, path) in [
                ("taper_end=8", "{op='M',points={16,48}},{op='L',points={16,16}},{op='L',points={48,16}}"),
                ("taper_start=8", "{op='M',points={48,16}},{op='L',points={16,16}},{op='L',points={16,48}}"),
            ] {
                let src = format!(
                    r##"path {{ width=64,height=64,stroke='#ffffff',stroke_width=8,{style}{taper},commands={{{path}}} }}"##
                );
                let px = paint_points(&src, &[(12, 12), (14, 50), (12, 51), (36, 19), (47, 19)])
                    .expect("headless EGL required");
                assert_eq!(
                    px.iter().map(|p| p.3).collect::<Vec<_>>(),
                    [&expect[..], &[255, 0]].concat(),
                    "{style}{taper}"
                );
            }
        }
        // Bent tighter than its half width, the outline folds over itself and still fills solid.
        let src = r##"path { width=64,height=64,stroke='#ffffff',stroke_width=16,taper_end=1,commands={{op='A',points={32,32,4,0,300}}} }"##;
        let px = paint_points(src, &[(32, 32), (28, 32), (32, 36), (32, 28), (26, 26)]).expect("headless EGL required");
        assert!(px.iter().all(|p| p.3 == 255), "{px:?}");
    }

    #[test]
    fn a_taper_ramps_each_open_run_to_a_hairline_and_leaves_closed_ones_to_the_stroker() {
        let lines = |points: &[(f32, f32)]| {
            let mut path = Path::new();
            path.move_to(points[0].0, points[0].1);
            for &(x, y) in &points[1..] {
                path.line_to(x, y);
            }
            path
        };
        let mut paint = Paint::default();
        paint.set_line_width(10.0);
        let ring = |path: &Path, taper| {
            let (_, outline) = tapered(runs(path, 1.0), &paint, taper, 1.0, true);
            let ring: Vec<_> = outline
                .verbs()
                .filter_map(|verb| match verb {
                    Verb::MoveTo(x, y) | Verb::LineTo(x, y) => Some(Point::new(x.into(), y.into())),
                    _ => None,
                })
                .collect();
            ring
        };
        // One side out along +y, the other back along its mirror.
        let left = |path: &Path, taper| {
            let ring = ring(path, taper);
            let (left, right) = ring.split_at(ring.len() / 2);
            assert!(left.iter().rev().map(|p| (p.x, -p.y)).eq(right.iter().map(|p| (p.x, p.y))), "{ring:?}");
            left.iter().map(|p| (p.x, p.y)).collect::<Vec<_>>()
        };
        let line = lines(&[(0.0, 0.0), (100.0, 0.0)]);
        // Full width from 20 px in to 30 px from the end.
        assert_eq!(left(&line, (20.0, 30.0)), [(0.0, 0.5), (20.0, 5.0), (70.0, 5.0), (100.0, 0.5)]);
        // A vertex on the ramp takes the width the ramp has there.
        let early = lines(&[(0.0, 0.0), (2.0, 0.0), (100.0, 0.0)]);
        let ramped = f64::from((0.5 + 4.5 * 2.0 / 20.0) as f32);
        assert_eq!(left(&early, (20.0, 30.0)), [(0.0, 0.5), (2.0, ramped), (20.0, 5.0), (70.0, 5.0), (100.0, 0.5)]);
        // A ramp shorter than the merge distance leaves the line full width, not tapering its length.
        assert_eq!(left(&line, (0.005, 0.0)), [(0.0, 5.0), (100.0, 5.0)]);
        // A repeated point changes nothing.
        let doubled = lines(&[(0.0, 0.0), (50.0, 0.0), (50.0, 0.0), (100.0, 0.0)]);
        let once = lines(&[(0.0, 0.0), (50.0, 0.0), (100.0, 0.0)]);
        assert_eq!(left(&doubled, (20.0, 30.0)), left(&once, (20.0, 30.0)));
        // Ramps that overlap peak thinner where they cross; ramps that just meet peak at full width.
        assert_eq!(left(&line, (60.0, 60.0)), [(0.0, 0.5), (50.0, 4.25), (100.0, 0.5)]);
        assert_eq!(left(&line, (50.0, 50.0)), [(0.0, 0.5), (50.0, 5.0), (100.0, 0.5)]);

        // A 45 degree turn mitres 5 / cos(22.5) px out; a near reversal passes the limit and bevels.
        let corner = Point::new(50.0, 0.0);
        let mitre = 5.0 / (std::f64::consts::PI / 8.0).cos();
        let bent = ring(&lines(&[(0.0, 0.0), (50.0, 0.0), (100.0, 50.0)]), (1.0, 1.0));
        assert!(bent.iter().any(|p| (p.distance(corner) - mitre).abs() < 1e-3), "{bent:?}");
        let hairpin = ring(&lines(&[(0.0, 0.0), (50.0, 0.0), (0.0, 2.0)]), (1.0, 1.0));
        assert!(hairpin.iter().all(|p| p.distance(corner) < 5.01 || p.x < 50.0), "{hairpin:?}");

        // Inside a 60 degree turn the offsets meet 5 * tan(30) = 2.9 px short of the corner, so
        // edges of at least twice that meet there; a shorter one on either side goes through it.
        let (corner, away) = (Point::new(100.0, 0.0), |d: f32| (100.0 + d / 2.0, d * 0.75_f32.sqrt()));
        for (path, through) in [
            (lines(&[(0.0, 0.0), (100.0, 0.0), away(8.0)]), false),
            (lines(&[(0.0, 0.0), (100.0, 0.0), away(6.0)]), true),
            (lines(&[away(6.0), (100.0, 0.0), (0.0, 0.0)]), true),
        ] {
            let bent = ring(&path, (1.0, 1.0));
            assert_eq!(bent.iter().any(|p| p.distance(corner) < 1e-3), through, "{bent:?}");
        }

        // A turn whose offsets stay under a pixel apart (0.2 rad: 1 px at this width) has no spur
        // through a centre point; the turns of a curl add up until one does.
        for (turn, bends, through) in [(0.05, 2, false), (0.25, 2, true), (0.05, 40, true)] {
            let mut at = vec![Point::ZERO, Point::new(50.0, 0.0)];
            for i in 1..=bends {
                let along = Vec2::from_angle(turn * f64::from(i));
                at.push(at[at.len() - 1] + along * if i == bends { 50.0 } else { 0.1 });
            }
            let bent = ring(&lines(&at.iter().map(|p| (p.x as f32, p.y as f32)).collect::<Vec<_>>()), (1.0, 1.0));
            let has = |at: Point| bent.iter().any(|p| p.distance(at) < 1e-3);
            assert_eq!(at[1..at.len() - 1].iter().any(|&p| has(p)), through, "{turn} x {bends}: {bent:?}");
            // The far leg keeps its width on both sides up to the ramp, 1 px from its end.
            let along = Vec2::from_angle(turn * f64::from(bends));
            let ramp = at[at.len() - 1] - along;
            assert!([5.0, -5.0].iter().all(|&h| has(ramp + along.turn_90() * h)), "{turn} x {bends}: {bent:?}");
        }

        // A 0.05 rad turn onto a last edge of `length`: 50 px on, a miter needs 0.25 px of edge, and
        // without it the last edge's offset starts at the turn. 0.1 px after a spur, that start lies
        // behind the spur's end, so the end follows that.
        for (spur, length, [miter, start, before]) in
            [(false, 0.4, [true, false, false]), (false, 0.2, [false, true, false]), (true, 0.6, [false, false, true])]
        {
            let into = Vec2::from_angle(if spur { 0.25 } else { 0.0 });
            let after = Vec2::from_angle(into.atan2() + 0.05);
            let corner = Point::new(50.0, 0.0);
            let turn = if spur { corner + into * 0.1 } else { corner };
            let end = turn + after * length;
            let bent = ring(&lines(&[Point::ZERO, corner, turn, end].map(|p| (p.x as f32, p.y as f32))), (1.0, 0.0));
            let has = |at: Point| bent.iter().any(|p| p.distance(at) < 1e-3);
            let inner = turn + after.turn_90() * 5.0;
            let found = [inner + after * 5.0 * 0.025_f64.tan(), inner, corner + into.turn_90() * 5.0].map(has);
            assert_eq!(found, [miter, start, before], "{spur} {length}: {bent:?}");
            assert!(has(end + after.turn_90() * 5.0), "the end is square to its edge: {bent:?}");
        }

        // Magnified past 64x, round caps stop gaining points.
        let mut round = paint.clone();
        round.set_line_cap(LineCap::Round);
        let (_, outline) = tapered(runs(&line, 1.0), &round, (20.0, 0.0), 1e-30, true);
        assert!(outline.verbs().count() < 100, "{}", outline.verbs().count());

        // Each subpath is its own run with its own ends.
        let mut two = lines(&[(0.0, 0.0), (40.0, 0.0)]);
        two.move_to(60.0, 0.0);
        two.line_to(100.0, 0.0);
        let (_, outline) = tapered(runs(&two, 1.0), &paint, (10.0, 10.0), 1.0, true);
        assert_eq!(outline.verbs().filter(|verb| matches!(verb, Verb::MoveTo(..))).count(), 2);

        let mut closed = lines(&[(0.0, 50.0), (10.0, 50.0), (10.0, 60.0)]);
        closed.close();
        let (closed, outline) = tapered(runs(&closed, 1.0), &paint, (20.0, 30.0), 1.0, true);
        assert_eq!(segments(&closed).iter().map(|s| s.1).collect::<Vec<_>>(), [true, false, false]);
        assert_eq!(outline.verbs().count(), 0);
        // Ends half a device pixel apart are two ends.
        let open = lines(&[(0.0, 50.0), (10.0, 50.0), (10.0, 60.0), (0.0, 50.05)]);
        let (closed, outline) = tapered(runs(&open, 0.1), &paint, (2.0, 3.0), 0.1, true);
        assert_eq!((closed.verbs().count(), outline.verbs().count() > 0), (0, true));
    }

    #[test]
    fn trims_stroke_a_fraction_of_the_whole_path_closing_segments_included() {
        let square = "{op='M',points={16,16}},{op='L',points={48,16}},{op='L',points={48,48}},{op='L',points={16,48}},{op='Z',points={}}";
        // Top, right, bottom, then the closing left side: 32 of the 128 px each.
        for (trim, expect) in [
            ("trim_end=0.5", [255, 255, 255, 0, 0]),
            ("trim_end=0.125", [255, 0, 0, 0, 0]),
            ("trim_start=0.75", [0, 0, 0, 0, 255]),
            ("trim_start=0.5,trim_end=0.5", [0, 0, 0, 0, 0]),
        ] {
            let src = format!(
                r##"path {{ width=64,height=64,stroke='#ffffff',stroke_width=4,{trim},commands={{{square}}} }}"##
            );
            let px =
                paint_points(&src, &[(24, 16), (40, 16), (48, 32), (32, 48), (16, 32)]).expect("headless EGL required");
            assert_eq!(px.iter().map(|p| p.3).collect::<Vec<_>>(), expect, "{trim}: {px:?}");
        }
        // A taper measures the stroke as trimmed: the half square ends in a point at (48,48).
        let src = format!(
            r##"path {{ width=64,height=64,stroke='#ffffff',stroke_width=4,trim_end=0.5,taper_end=8,commands={{{square}}} }}"##
        );
        let px = paint_points(&src, &[(48, 40), (49, 46)]).expect("headless EGL required");
        assert_eq!((px[0].3, px[1].3), (255, 0), "{px:?}");
        // The length runs on across subpaths: three quarters is all of the first and half the second.
        let src = r##"path { width=64,height=64,stroke='#ffffff',stroke_width=4,trim_end=0.75,commands={
            {op='M',points={8,8}},{op='L',points={24,8}},{op='L',points={24,24}},{op='L',points={8,24}},{op='Z',points={}},
            {op='A',points={48,48,8,0,360}}
        } }"##;
        let px = paint_points(src, &[(8, 16), (53, 53), (48, 56), (40, 48), (48, 40)]).expect("headless EGL required");
        assert_eq!(px.iter().map(|p| p.3).collect::<Vec<_>>(), [255, 255, 255, 0, 0], "{px:?}");
    }

    #[test]
    fn dashes_lie_on_the_untrimmed_path_join_at_corners_and_restart_each_subpath() {
        let square = "{op='M',points={16,16}},{op='L',points={48,16}},{op='L',points={48,48}},{op='L',points={16,48}},{op='Z',points={}}";
        let alphas = |src: &str, points: &[(usize, usize)]| {
            paint_points(src, points).expect("headless EGL required").iter().map(|p| p.3).collect::<Vec<_>>()
        };
        // `{8}` repeats to 8 on, 8 off; offset 4 lays dashes at 0-4, 12-20, 28-36, 44-52, 60-68 and
        // 124-128 px along the path. The first ends at x = 20, so pixel 19 sees a 1 px shift.
        // 28-36 turns the top-right corner, so it needs the miter at (49,15); 60-68 turns the
        // bottom-right, and a half trim cuts it there, half the path's length. 124-128 and 0-4 meet
        // at the start, one dash with the miter at (15,15).
        for (style, expect) in [
            ("", [255, 0, 255, 255, 255, 255]),
            ("trim_end=0.5,", [255, 0, 255, 255, 0, 0]),
            ("trim_axis='x',", [255, 0, 255, 255, 255, 255]),
        ] {
            let src = format!(
                r##"path {{ width=64,height=64,stroke='#ffffff',stroke_width=4,stroke_dash={{8}},stroke_dash_offset=4,{style}commands={{{square}}} }}"##
            );
            let points = [(19, 16), (24, 16), (32, 16), (49, 15), (45, 49), (15, 15)];
            assert_eq!(alphas(&src, &points), expect, "{style}");
        }
        // Dashes at 0-8 and 12-16 of every 20 px, so x 12-20 and 24-28 on the second subpath. The
        // first is 42 px; a pattern run on would start the second 2 px in and end its dash at x = 18.
        let src = r##"path { width=64,height=64,stroke='#ffffff',stroke_width=4,stroke_dash={8,4,4,4},commands={
            {op='M',points={8,16}},{op='L',points={50,16}},{op='M',points={12,40}},{op='L',points={56,40}}
        } }"##;
        assert_eq!(alphas(src, &[(16, 40), (19, 40), (21, 40), (25, 40)]), [255, 255, 0, 255]);
        let dashed = |pattern: &str, points: &[(usize, usize)]| {
            alphas(
                &format!(
                    r##"path {{ width=64,height=64,stroke='#ffffff',stroke_width=4,{pattern},commands={{{square}}} }}"##
                ),
                points,
            )
        };
        // The seam joins on a closed subpath followed by another, too.
        assert_eq!(dashed("stroke_dash={8},stroke_dash_offset=4", &[(15, 15)]), [255]);
        let src = format!(
            r##"path {{ width=64,height=64,stroke='#ffffff',stroke_width=4,stroke_dash={{8}},stroke_dash_offset=4,commands={{{square},{{op='M',points={{56,60}}}},{{op='L',points={{60,60}}}}}} }}"##
        );
        assert_eq!(alphas(&src, &[(15, 15)]), [255]);
        let src = format!(
            r##"path {{ width=64,height=64,stroke='#ffffff',stroke_width=4,stroke_dash={{8}},stroke_dash_offset=4,commands={{{{op='M',points={{56,60}}}},{{op='L',points={{60,60}}}},{square}}} }}"##
        );
        assert_eq!(alphas(&src, &[(15, 15)]), [255], "and on a closed subpath after another");
        // A short dash with round caps is a dot.
        let dots = dashed("stroke_cap='round',stroke_dash={0.1,7.9}", &[(24, 16), (28, 16)]);
        assert!(dots[0] >= 250 && dots[1] == 0, "{dots:?}");
        // A zero gap joins its dashes: abutting butt caps would leave a seam at x = 23.5.
        assert_eq!(dashed("stroke_dash={7.5,0}", &[(23, 16)]), [255]);
        // Only zero-length dashes draw nothing, at any count.
        assert_eq!(dashed("stroke_dash={0,1/1024}", &[(24, 16), (48, 40)]), [0, 0]);
        // 128000 dashes on a 128 px square: past the ceiling, so solid.
        assert_eq!(dashed("stroke_dash={0.0005}", &[(24, 16), (48, 40)]), [255, 255]);
        // Two subpaths of 32 + 1/8192 and 32 - 7/8192 px hold 65537 dashes of 1/2048 px between
        // them, past the ceiling though their length is 65535.25 periods.
        let src = r##"path { width=64,height=64,stroke='#ffffff',stroke_width=4,stroke_dash={1/2048},commands={
            {op='M',points={8,16}},{op='L',points={40.0001220703125,16}},
            {op='M',points={8,40}},{op='L',points={39.9991455078125,40}}
        } }"##;
        assert_eq!(alphas(src, &[(20, 16), (20, 40)]), [255, 255]);
    }

    #[test]
    fn a_cut_on_a_vertex_keeps_its_cap() {
        // 40 px along +x, then 13 px at `turn`. A cut rounded to f32 lands up to 2e-6 px past the
        // vertex, too short a last edge for femtovg to take a cap's direction from.
        let all: Vec<_> = (0..64 * 64).map(|i| (i % 64, i / 64)).collect();
        for (turn, cap) in
            [30.0_f64, 60.0, 90.0, 120.0].into_iter().flat_map(|turn| [(turn, "round"), (turn, "square")])
        {
            let far = Point::new(48.0, 40.0) + Vec2::from_angle(turn.to_radians()) * 13.0;
            let (near, far) = ("{8,40}".to_owned(), format!("{{{},{}}}", far.x, far.y));
            for (from, to, cut, short) in [
                (&near, &far, "trim_end=40/53", "trim_end=39.99/53"),
                (&far, &near, "trim_start=13/53", "trim_start=13.01/53"),
                (&near, &far, "stroke_dash={5.9,28.2,5.9,99}", "stroke_dash={5.9,28.2,5.89,99}"),
                (&near, &far, "trim_axis='x',trim_end=0.75000005", "trim_axis='x',trim_end=47.99/64"),
            ] {
                // From 90 degrees on the second leg lies inside the band, so nothing is cut there.
                if turn >= 90.0 && cut.contains("axis") {
                    continue;
                }
                let shot = |style: &str| {
                    let src = format!(
                        r##"path {{ width=64,height=64,stroke='#ffffff',stroke_width=12,stroke_cap='{cap}',stroke_join='round',{style},commands={{
                        {{op='M',points={from}}},{{op='L',points={{48,40}}}},{{op='L',points={to}}} }} }}"##
                    );
                    paint_points(&src, &all).expect("headless EGL required")
                };
                let (on, short) = (shot(cut), shot(short));
                let lost = short.iter().zip(&on).map(|(short, on)| short.3.saturating_sub(on.3)).max();
                assert!(lost < Some(20), "{cap}, {cut} at {turn}: {lost:?} of 255 lost");
            }
        }
    }

    #[test]
    fn a_loop_back_to_its_start_is_no_sliver() {
        let (a, b) = (Point::ZERO, Point::new(20.0, 0.0));
        let turn = CubicBez::new(b, Point::new(40.0, -20.0), Point::new(40.0, 20.0), b);
        let mut out = Path::new();
        append_run(&mut out, vec![PathSeg::Line(Line::new(a, b)), PathSeg::Cubic(turn)]);
        assert_eq!(segments(&out).len(), 2);
    }

    /// Every pixel's alpha of a 64 px white `path` with `style` and `commands`.
    fn alphas(style: &str, commands: &str) -> Vec<u8> {
        let all: Vec<_> = (0..64 * 64).map(|i| (i % 64, i / 64)).collect();
        let src = format!("path {{ width=64,height=64,stroke='#ffffff',{style},commands={{{commands}}} }}");
        paint_points(&src, &all).expect("headless EGL required").iter().map(|p| p.3).collect()
    }

    #[test]
    fn a_subpath_closes_or_not_before_its_dashes_do() {
        // A full sweep without a `Z` misses its start by about 1e-5 px: closed all the same, so it
        // keeps its width, and the dash across the start is the one a `Z` would join.
        let sweep = "{op='A',points={32,32,20,-90,360}}";
        let dashes = "stroke_width=6,stroke_dash={6,4},stroke_dash_offset=5";
        let plain = alphas(dashes, sweep);
        assert!(plain == alphas(&format!("{dashes},taper_start=20"), sweep), "tapers at the start");
        assert!(plain == alphas(dashes, &format!("{sweep},{{op='Z',points={{}}}}")), "a seam at the start");
        // A dash that loops back to its own start lies on an open path, and starts at its tip: half
        // 0.7 px wide at (35,30).
        let looped = "{op='M',points={30,30}},{op='L',points={40,30}},{op='L',points={40,40}},{op='L',points={30,40}},{op='L',points={30,30}},{op='L',points={0,30}}";
        let px = alphas("stroke_width=6,stroke_dash={40,5},taper_start=60", looped);
        assert_eq!((px[32 * 64 + 34], px[27 * 64 + 34]), (0, 0));
        // An x trim that keeps the start of a closed path keeps it whole there, solid as dashed.
        let square = "{op='M',points={30,5}},{op='L',points={55,5}},{op='L',points={55,55}},{op='L',points={5,55}},{op='L',points={5,5}},{op='Z',points={}}";
        for dash in ["", "stroke_dash={150,1},"] {
            let px = alphas(
                &format!("stroke_width=6,{dash}trim_axis='x',trim_start=0.2,trim_end=0.8,taper_start=10"),
                square,
            );
            assert!((26..34).all(|x| px[3 * 64 + x] == 255), "{dash} pinches: {:?}", &px[3 * 64 + 22..3 * 64 + 38]);
        }
    }

    #[test]
    fn a_tapered_dash_shades_as_the_others() {
        // Round caps longer than the gap overlap from one dash to the next: 128, and up to 154 where two
        // antialiased edges cross. A second draw of the overlap makes it 192.
        let line = "{op='M',points={4,32}},{op='L',points={60,32}}";
        for stroke in ["'#ffffff80'", "{gradient='linear',stops={{0,'#ffffff80'},{1,'#ffffff80'}}}"] {
            let style = format!("stroke_width=8,stroke={stroke},stroke_cap='round',stroke_dash={{6,4}},taper_end=16");
            let peak = alphas(&style, line).into_iter().max();
            assert!(peak <= Some(160), "{stroke}: {peak:?}");
        }
        // Between pixel rows, a hairline's dash at the end of the ramp and one far past it. The last is
        // 1.5 device pixels wide too, drawn 4 times as large under a `scale` of a quarter.
        let large = "{op='M',points={16,128}},{op='L',points={240,128}}";
        let quarter = "width=256,height=256,scale=0.25,origin={x=0,y=0},stroke_dash={16,16},taper_start=80";
        for (width, style, line) in [
            (0.5, "stroke_dash={4,4},taper_start=20", line),
            (1.0, "stroke_dash={4,4},taper_start=20", line),
            (1.5, "stroke_dash={4,4},taper_start=20", line),
            (6.0, quarter, large),
        ] {
            let px = alphas(&format!("stroke_width={width},{style}"), line);
            let column = |x: usize| (28..36).map(|y| i32::from(px[y * 64 + x])).sum::<i32>();
            assert!((column(22) - column(46)).abs() <= 8, "{width}: {} then {}", column(22), column(46));
        }
    }

    #[test]
    fn dashes_are_cut_from_one_taper_over_the_trimmed_stroke() {
        // Dashes at 0-6 of every 10 px, 8 px wide on y 28..36, cut at x = 54 inside one or at x = 48
        // in a gap; the 16 px ramp ends there. Rows 28 and 31 are 3.5 and 0.5 px off the centre.
        for axis in ["length", "x"] {
            // Cutting 14 px off the start moves no dash: 14-16 is left of the second, 26-30 still a gap.
            for (start, end, tip) in [(0, 54, true), (0, 48, false), (14, 54, true)] {
                let src = format!(
                    r##"path {{ width=64,height=64,stroke='#ffffff',stroke_width=8,stroke_dash={{6,4}},taper_end=16,trim_axis='{axis}',trim_start={start}/64,trim_end={end}/64,commands={{
                    {{op='M',points={{0,32}}}},{{op='L',points={{64,32}}}} }} }}"##
                );
                let points = [
                    (11, 28),
                    (14, 28),
                    (17, 31),
                    (25, 28),
                    (27, 31),
                    (30, 28),
                    (43, 28),
                    (43, 31),
                    (47, 31),
                    (51, 31),
                    (51, 29),
                ];
                let px = paint_points(&src, &points).expect("headless EGL required");
                let lit: Vec<_> = px.iter().map(|p| p.3 > 127).collect();
                assert_eq!(
                    lit,
                    [start == 0, true, false, true, false, true, false, true, false, tip, false],
                    "{axis} {start}-{end}: {px:?}"
                );
            }
        }
    }

    #[test]
    fn dashes_know_where_they_lie_on_the_trimmed_stroke() {
        let lines = |subpaths: &[&[(f32, f32)]], close: bool| {
            let mut path = Path::new();
            for points in subpaths {
                path.move_to(points[0].0, points[0].1);
                points[1..].iter().for_each(|&(x, y)| path.line_to(x, y));
                if close && points.len() > 2 {
                    path.close();
                }
            }
            path
        };
        let tens = |offset: f64| Dashes { lengths: vec![10.0, 10.0], offset };
        let placed = |runs: &[Run]| {
            let round = |v: f64| (v * 1e3).round() / 1e3;
            runs.iter()
                .map(|run| (round(run.parts[0].start().x), round(run.before), round(run.after)))
                .collect::<Vec<_>>()
        };
        // Two 100 px lines, the middle half of their 200 px kept: 50-100 of the first, 0-50 of the second.
        let two = lines(&[&[(0.0, 0.0), (100.0, 0.0)], &[(0.0, 50.0), (30.0, 50.0), (100.0, 50.0)]], false);
        assert_eq!(
            placed(&trimmed(&two, (0.25, 0.75), None, &tens(0.0), 1.0)),
            [(60.0, 10.0, 30.0), (80.0, 30.0, 10.0), (0.0, 0.0, 40.0), (20.0, 20.0, 20.0), (40.0, 40.0, 0.0)]
        );
        // A band edge in a gap: the stroke still begins there.
        assert_eq!(
            placed(&trimmed(&two, (0.0, 1.0), Some((35.0, 65.0)), &tens(0.0), 1.0))[..2],
            [(40.0, 5.0, 15.0), (60.0, 25.0, 0.0)]
        );
        // A 40 px square from its top-left corner, then a line. Whole, the square has no ends. The
        // left half is one 80 px stroke through the corner, and so is the dash across it.
        let square =
            lines(&[&[(0.0, 0.0), (40.0, 0.0), (40.0, 40.0), (0.0, 40.0)], &[(0.0, 60.0), (15.0, 60.0)]], true);
        let whole = trimmed(&square, (0.0, 1.0), None, &tens(5.0), 1.0);
        assert_eq!(whole.iter().filter(|run| run.before == f64::INFINITY && run.after == f64::INFINITY).count(), 8);
        assert_eq!(placed(&whole[8..]), [(0.0, 0.0, 10.0)]);
        let half = trimmed(&square, (0.0, 1.0), Some((0.0, 20.0)), &tens(5.0), 1.0);
        assert_eq!(
            placed(&half),
            [
                (0.0, 55.0, 15.0),
                (15.0, 75.0, 0.0),
                (20.0, 0.0, 75.0),
                (5.0, 15.0, 55.0),
                (0.0, 35.0, 35.0),
                (0.0, 0.0, 10.0)
            ]
        );
        assert_eq!(half[0].parts[0].start().y, 5.0, "the dash across the corner is one run");
        // The same after another subpath, so the square starts 15 px along the path.
        let later = lines(&[&[(0.0, 60.0), (15.0, 60.0)], &[(0.0, 0.0), (40.0, 0.0), (40.0, 40.0), (0.0, 40.0)]], true);
        assert_eq!(placed(&trimmed(&later, (0.0, 1.0), Some((0.0, 20.0)), &tens(5.0), 1.0))[1..], placed(&half)[..5]);
        // Undashed, a path that leaves the band and comes back is two strokes.
        let there = lines(&[&[(0.0, 0.0), (40.0, 0.0), (40.0, 40.0), (0.0, 40.0)]], false);
        assert_eq!(trimmed(&there, (0.0, 1.0), Some((0.0, 20.0)), &SOLID, 1.0).len(), 2);
        // The right half misses the start: two cut ends, no join.
        let right = trimmed(&square, (0.0, 1.0), Some((20.0, 40.0)), &tens(5.0), 1.0);
        assert_eq!(placed(&right)[0], (20.0, 0.0, 75.0));

        // Half widths along x of the dashes a taper reaches, and where the others start.
        let mut paint = Paint::default();
        paint.set_line_width(10.0);
        let line = lines(&[&[(0.0, 0.0), (100.0, 0.0)]], false);
        let drawn = |taper| {
            let (plain, outline) = tapered(trimmed(&line, (0.0, 1.0), None, &tens(0.0), 1.0), &paint, taper, 1.0, true);
            let starts = segments(&plain).iter().map(|s| s.0.start().x).collect::<Vec<_>>();
            let edge = outline.verbs().filter_map(|verb| match verb {
                Verb::MoveTo(x, y) | Verb::LineTo(x, y) if y > 0.0 => Some((x, y)),
                _ => None,
            });
            (starts, edge.collect::<Vec<_>>())
        };
        // A dash that starts where the ramp ends, at 20, is off it. The end ramp starts at 75.
        let half = |along: f64, over: f64| (0.5 + 4.5 * (along / over)) as f32;
        let (plain, edge) = drawn((20.0, 25.0));
        assert_eq!(plain, [20.0, 40.0, 60.0]);
        assert_eq!(edge, [(0.0, 0.5), (10.0, half(10.0, 20.0)), (80.0, half(20.0, 25.0)), (90.0, half(10.0, 25.0))]);
        // One that ends where the end ramp starts is off it, and a ramp that ends inside a dash bends there.
        let (plain, edge) = drawn((25.0, 30.0));
        assert_eq!(plain, [40.0, 60.0]);
        assert_eq!(edge[2..5], [(20.0, half(20.0, 25.0)), (25.0, 5.0), (30.0, 5.0)]);
        let (plain, edge) = drawn((0.0, 35.0));
        assert_eq!(plain, [0.0, 20.0, 40.0]);
        assert_eq!(edge[..3], [(60.0, 5.0), (65.0, 5.0), (70.0, half(30.0, 35.0))]);
        // Ramps longer than the stroke cross at 100 * 90 / 150 = 60, or inside the dash 40-50.
        assert_eq!(drawn((90.0, 60.0)).1[6..8], [(60.0, half(60.0, 90.0)), (70.0, half(30.0, 60.0))]);
        let crossed = drawn((90.0, 110.0));
        assert!(crossed.0.is_empty());
        assert_eq!(crossed.1[4..7], [(40.0, half(40.0, 90.0)), (45.0, half(45.0, 90.0)), (50.0, half(50.0, 110.0))]);
    }

    #[test]
    fn an_x_trim_cuts_a_line_and_a_curve_where_x_crosses_the_band() {
        let mut line = Path::new();
        line.move_to(0.0, 10.0);
        line.line_to(100.0, 10.0);
        let cut = trimmed(&line, (0.0, 1.0), Some((20.0, 60.0)), &SOLID, 1.0);
        assert_eq!((cut.len(), cut[0].parts.len()), (1, 1));
        assert_eq!((cut[0].parts[0].start(), cut[0].parts[0].end()), (Point::new(20.0, 10.0), Point::new(60.0, 10.0)));

        // x(t) = 100t, so the band edges fall at t = 0.2 and 0.6.
        let mut curve = Path::new();
        curve.move_to(0.0, 0.0);
        curve.bezier_to(100.0 / 3.0, 50.0, 200.0 / 3.0, -50.0, 100.0, 0.0);
        let cut = trimmed(&curve, (0.0, 1.0), Some((20.0, 60.0)), &SOLID, 1.0);
        assert_eq!((cut.len(), cut[0].parts.len()), (1, 1));
        let (start, end) = (cut[0].parts[0].start(), cut[0].parts[0].end());
        assert!((start.x - 20.0).abs() < ACCURACY && (end.x - 60.0).abs() < ACCURACY, "{start:?} {end:?}");
    }

    #[test]
    fn an_x_trim_caps_its_cut_ends_and_shift_moves_the_geometry_not_the_band() {
        let line = "{op='M',points={0,32}},{op='L',points={64,32}}";
        let alpha = |style: &str, at: &[(usize, usize)]| {
            let src = format!(
                r##"path {{ width=64,height=64,stroke='#ffffff',stroke_width=8,trim_axis='x',{style},commands={{{line}}} }}"##
            );
            paint_points(&src, at).expect("headless EGL required").iter().map(|p| p.3).collect::<Vec<_>>()
        };
        // The band is x 16..48; a round cap reaches 4 px past each cut, a butt end stops at it.
        assert_eq!(
            alpha("trim_start=0.25,trim_end=0.75,stroke_cap='round'", &[(13, 32), (50, 32), (10, 32)])[..2],
            [255, 255]
        );
        assert_eq!(alpha("trim_start=0.25,trim_end=0.75", &[(13, 32), (50, 32), (10, 32)]), [0, 0, 0]);
        // Shifted 20 px right the line spans 20..84; the band 0..32 does not follow it.
        assert_eq!(alpha("trim_end=0.5,shift={x=20,y=0}", &[(10, 32), (25, 32), (40, 32)]), [0, 255, 0]);
    }

    #[test]
    fn arcs_sweep_clockwise_and_holes_ignore_winding() {
        let src = r##"path { width=64,height=64,stroke='#ffffff',stroke_width=4,commands={{op='A',points={32,32,20,0,90}}} }"##;
        let px = paint_points(src, &[(46, 46), (46, 18), (32, 32)]).expect("headless EGL required");
        assert_eq!((px[0].3, px[1].3, px[2].3), (255, 0, 0), "{px:?}");
        // Inside a subpath a line joins the arc's start; anticlockwise from 3 o'clock reaches 12.
        let src = r##"path { width=64,height=64,stroke='#ffffff',stroke_width=4,commands={
            {op='M',points={32,60}},{op='A',points={32,32,20,0,-90}},{op='L',points={4,12}}
        }}"##;
        let px = paint_points(src, &[(42, 46), (46, 18), (46, 46), (18, 12)]).expect("headless EGL required");
        assert_eq!((px[0].3, px[1].3, px[2].3, px[3].3), (255, 255, 0, 255), "{px:?}");
        // A wedge's corners stay sharp: no repeated point for anti-aliasing to draw out as a spike,
        // whether a line or a move reaches the arc's start. A sweep past 360 is the full circle.
        for commands in [
            "{op='M',points={32,32}},{op='A',points={32,32,20,0,90}},{op='Z',points={}}",
            "{op='M',points={32,32}},{op='L',points={52,32}},{op='A',points={32,32,20,0,90}},{op='Z',points={}}",
            "{op='M',points={32,32}},{op='L',points={52.001,32}},{op='A',points={32,32,20,0,90}},{op='Z',points={}}",
        ] {
            let src = format!(r##"path {{ width=64,height=64,fill='#ffffff',commands={{{commands}}} }}"##);
            let px = paint_points(&src, &[(46, 32), (46, 31), (50, 31), (53, 32)]).expect("headless EGL required");
            assert_eq!(px[0].3, 255, "{commands}: {px:?}");
            assert!(px[1..].iter().all(|p| p.3 == 0), "{commands}: {px:?}");
        }
        // A hole outside every solid subpath counts -1 and fills.
        let src =
            r##"path { width=64,height=64,fill='#ffffff',commands={{op='A',points={32,32,8,0,360},hole=true}} }"##;
        assert_eq!(paint_points(src, &[(32, 32)]).expect("headless EGL required")[0].3, 255);
        let src = r##"path { width=64,height=64,fill='#ffffff',commands={{op='A',points={32,32,20,45,720}}} }"##;
        let px = paint_points(src, &[(32, 14), (14, 32), (32, 50), (50, 32)]).expect("headless EGL required");
        assert!(px.iter().all(|p| p.3 == 255), "{px:?}");
        let src = r##"path { width=64,height=64,stroke='#ffffff',stroke_width=4,commands={{op='A',points={32,32,20,0,0}}} }"##;
        let px = paint_points(src, &[(52, 32), (32, 32)]).expect("headless EGL required");
        assert!(px.iter().all(|p| p.3 == 0), "{px:?}");

        let outer = "{op='M',points={8,8}},{op='L',points={56,8}},{op='L',points={56,56}},{op='L',points={8,56}},{op='Z',points={}}";
        for (inner, centre) in [
            (
                "{op='M',points={24,24},hole=true},{op='L',points={40,24}},{op='L',points={40,40}},{op='L',points={24,40}}",
                0,
            ),
            ("{op='M',points={24,24}},{op='L',points={24,40}},{op='L',points={40,40}},{op='L',points={40,24}}", 255),
            ("{op='A',points={32,32,8,0,-360},hole=true}", 0),
            // Two overlapping holes count -2 inside the solid square: nonzero, so it paints again.
            (
                "{op='A',points={32,32,8,0,360},hole=true},{op='Z',points={}},{op='A',points={32,32,8,0,360},hole=true}",
                255,
            ),
        ] {
            let src = format!(r##"path {{ width=64,height=64,fill='#ffffff',commands={{{outer},{inner}}} }}"##);
            let px = paint_points(&src, &[(32, 32), (16, 16), (2, 2)]).expect("headless EGL required");
            assert_eq!((px[0].3, px[1].3, px[2].3), (centre, 255, 0), "{inner}: {px:?}");
        }
    }
}
