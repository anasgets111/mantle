//! `shape`: a box's shape as one closed contour of path commands, then any `hole` contours, each
//! point placed against the box's size where it is painted and hit.

use std::cell::RefCell;
use std::f64::consts::{PI, TAU};
use std::rc::Rc;

use kurbo::Shape as _;
use kurbo::{Affine, BezPath, CubicBez, ParamCurve, ParamCurveDeriv, PathEl, Point, Rect};
use linesweeper::{BinaryOp, FillRule};
use mlua::Value;

use super::melt::{Melt, PartInput};
use super::prop::Prop;
use super::vector_path::{COORD_MAX, PathCommand, PathData, PathOp, Segment, Tweened, push};
use super::{LayoutError, Property, input, invalid, preview_for_error, style::parse_percent};
use crate::geometry::LogicalRect;
use crate::lua::luacats::{lua_shape, spelled};

lua_shape! {
    /// A point `px` from an edge or the centre of the box, or from `"NN%"` of its width or height.
    #[alias = "ShapeAnchor"]
    pub(crate) struct AnchorInput {
        from: String,
        px: Option<f32>,
    }
}

lua_shape! {
    /// As a `PathCommand`: each coordinate is px from the box's top left, `"NN%"` of its width or
    /// height, or an `ShapeAnchor`; a radius or angle is a number.
    #[alias = "ShapeCommand"]
    pub(crate) struct ShapeCommand {
        op: PathOp,
        points: Vec<Coord>,
        hole: Option<bool>,
        radius: Option<f32>,
        corner_smoothing: Option<f32>,
    }
}

lua_shape! {
    /// Either `commands` as one closed contour (an `M`, at least two more commands, then `Z`) followed by any closed contours whose `M` sets `hole = true`, or `parts` joined by a `melt` px fillet (default `0`).
    #[alias = "Shape"]
    struct ShapeInput {
        commands: Option<Vec<ShapeCommand>>,
        melt: Option<f32>,
        parts: Option<Vec<PartInput>>,
    }
}

/// One number of a command: `px` plus a share of the box's width or height, whichever its slot
/// is; an edge's name holds it to its own axis, `0` for x.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Coord {
    pub(super) px: f32,
    pub(super) share: f32,
    pub(super) axis: Option<usize>,
}

spelled!(Coord => "ShapePoint");

const MAX_SHARE: f32 = 16.0;

impl super::input::Input for Coord {
    fn from_value(property: &str, key: &str, value: &Value) -> Result<Option<Self>, LayoutError> {
        // A share past 1600% could only land outside the coordinate bound, where femtovg hangs.
        let percent = |s: &str| {
            parse_percent(s)
                .filter(|share| *share <= MAX_SHARE)
                .ok_or_else(|| invalid(property, format!("`{key}`: {s} is not \"NN%\" up to 1600%")))
        };
        Ok(Some(match value {
            Value::String(s) => Coord { px: 0.0, share: percent(&s.to_string_lossy())?, axis: None },
            Value::Table(table) => {
                let AnchorInput { from, px } = AnchorInput::read(&format!("{property}.{key}"), table)?;
                let (share, axis) = match from.as_str() {
                    "left" => (0.0, Some(0)),
                    "right" => (1.0, Some(0)),
                    "top" => (0.0, Some(1)),
                    "bottom" => (1.0, Some(1)),
                    "center" => (0.5, None),
                    other => (percent(other)?, None),
                };
                Coord { px: px.unwrap_or(0.0), share, axis }
            }
            other => match super::value_as_f32(property, other)? {
                Some(px) => Coord { px, share: 0.0, axis: None },
                None => return Ok(None),
            },
        }))
    }
}

/// A box's own outline, replacing its rounded rectangle.
#[derive(Debug, Clone, PartialEq)]
pub enum Shape {
    /// Each number's px part; a coordinate also has its share of the box in `shares`.
    Contour {
        path: PathData,
        shares: Vec<[f32; 2]>,
        /// Display scaling, applied where the contour is placed so scaled copies share `holes`.
        scale: f32,
        holes: Holes,
    },
    Melt(Melt),
}

/// A holed contour resolved at the two sizes last asked for, newest first: paint's box and the
/// region's snapped one. Always equal, as it holds only what the contour already says.
#[derive(Debug, Clone, Default)]
pub struct Holes(Rc<RefCell<Vec<Rc<Holed>>>>);

impl PartialEq for Holes {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// A holed contour on a box of `size` at the origin: the outline less the union of its holes.
#[derive(Debug)]
pub struct Holed {
    size: (f32, f32),
    path: BezPath,
    voids: Vec<bool>,
    /// `None` when the holes leave nothing.
    bounds: Option<Rect>,
}

impl Holed {
    /// Each hole by its own non-zero rule first, so a self-crossing hole cannot cancel another.
    fn new(placed: &BezPath, size: (f32, f32)) -> Self {
        let mut loops = placed.subpaths().map(|l| BezPath::from_vec(l.to_vec()));
        let outline = loops.next().unwrap_or_default();
        let holes: BezPath = loops
            .filter_map(|hole| boolean(&hole, &BezPath::new(), BinaryOp::Union))
            .flat_map(|(hole, _)| hole)
            .collect();
        let (path, voids) = boolean(&outline, &holes, BinaryOp::Difference)
            .unwrap_or_else(|| (placed.clone(), placed.subpaths().enumerate().map(|(i, _)| i > 0).collect()));
        let bounds = (!path.is_empty()).then(|| path.bounding_box());
        Self { size, path, voids, bounds }
    }
}

/// `op` of `a` and `b` by the non-zero rule, as loops that never cross and whether each bounds a
/// void; `None` only for a non-finite or unclosed path, which the parser and `place` rule out.
pub fn boolean(a: &BezPath, b: &BezPath, op: BinaryOp) -> Option<(BezPath, Vec<bool>)> {
    let set = linesweeper::binary_op(a, b, FillRule::NonZero, op).ok()?;
    Some((set.contours().flat_map(|c| c.path.iter()).collect(), set.contours().map(|c| !c.outer).collect()))
}

/// `path` with each coordinate placed on a box of `size`, drawn `scale` times as large from `origin`.
fn placed(path: &PathData, shares: &[[f32; 2]], size: (f32, f32), origin: (f32, f32), scale: f32) -> BezPath {
    let mut path = path.clone();
    for (n, share) in path.points.iter_mut().zip(shares) {
        *n = place(*n, *share, size);
    }
    path.bez(origin, scale)
}

/// What `make` builds for `size`, from `cache` when it is one of the two sizes last asked for.
pub(super) fn recent<T>(
    cache: &RefCell<Vec<Rc<T>>>,
    size: (f32, f32),
    size_of: impl Fn(&T) -> (f32, f32),
    make: impl FnOnce() -> T,
) -> Rc<T> {
    let mut cache = cache.borrow_mut();
    let same = |held: (f32, f32)| (held.0 - size.0).abs() < 1e-3 && (held.1 - size.1).abs() < 1e-3;
    let found = match cache.iter().position(|held| same(size_of(held))) {
        Some(at) => cache.remove(at),
        None => Rc::new(make()),
    };
    cache.insert(0, found.clone());
    cache.truncate(2);
    found
}

/// From a box of config px at the origin to one at `rect`, drawn `scale` times as large.
pub(super) fn to_box(scale: f32, rect: LogicalRect) -> Affine {
    let s = f64::from(scale);
    Affine::new([s, 0.0, 0.0, s, rect.x.into(), rect.y.into()])
}

/// The vertex cap of the polyline `mantle_sdf` measures, two to each `vec4` of `mantle_shape`.
pub const SDF_POINTS: usize = 256;

/// Ends each closed loop of a `mantle_shape` with more than one; `mantle_sdf` skips an edge touching it.
const SDF_BREAK: Point = Point::new(1e9, 1e9);

/// The loops `mantle_shape` holds: four vertices, a closing one and a break each.
pub(super) const SDF_LOOPS: usize = SDF_POINTS / 6;

impl Shape {
    /// The outline of a box at `rect`, each placed coordinate held to [`COORD_MAX`]. Holes subtract
    /// their union, so where two overlap or one crosses the outline the whole hole is empty, and
    /// the loops left never cross: non-zero, even-odd and paint's solidity all read them alike.
    pub fn bez(&self, rect: LogicalRect) -> BezPath {
        match self {
            Self::Contour { path, shares, scale, .. } => {
                let size = (rect.width / scale, rect.height / scale);
                // Placed at `rect` directly: placing at the origin and then moving it cost a 48-cell
                // rotating repaint 0.14 ms a frame (#202).
                match self.holed(rect) {
                    Some(holed) => to_box(*scale, rect) * &holed.path,
                    None => placed(path, shares, size, (rect.x, rect.y), *scale),
                }
            }
            Self::Melt(melt) => melt.placed(rect) * &melt.traced(rect).path,
        }
    }

    /// A holed contour resolved for `rect`'s size, from the cache when that size was resolved last
    /// or the time before; `None` for a contour without holes, or a melt.
    pub fn holed(&self, rect: LogicalRect) -> Option<Rc<Holed>> {
        let Self::Contour { path, shares, scale, holes } = self else { return None };
        if !path.segments.iter().any(|s| s.hole) {
            return None;
        }
        let size = (rect.width / scale, rect.height / scale);
        let make = || Holed::new(&placed(path, shares, size, (0.0, 0.0), 1.0), size);
        Some(recent(&holes.0, size, |holed| holed.size, make))
    }

    /// Each loop of the outline flattened to within `tolerance` px; a melt is already chords.
    pub fn polygon(&self, rect: LogicalRect, tolerance: f64) -> Vec<Vec<Point>> {
        if let Self::Melt(melt) = self {
            let placed = melt.placed(rect);
            return melt.traced(rect).loops.iter().map(|l| l.iter().map(|p| placed * *p).collect()).collect();
        }
        let mut loops: Vec<Vec<Point>> = Vec::new();
        kurbo::flatten(self.bez(rect), tolerance, |element| match (element, loops.last_mut()) {
            (PathEl::MoveTo(p), _) => loops.push(vec![p]),
            (PathEl::LineTo(p), Some(l)) => l.push(p),
            _ => {}
        });
        loops.into_iter().map(apart).collect()
    }

    /// Whether each loop of [`polygon`](Self::polygon) bounds a void, which paint fills as a hole.
    pub fn voids(&self, rect: LogicalRect) -> Vec<bool> {
        match self {
            Self::Contour { .. } => self.holed(rect).map_or_else(|| vec![false], |holed| holed.voids.clone()),
            Self::Melt(melt) => melt.traced(rect).voids.clone(),
        }
    }

    /// Whether the outline at `rect` holds `p`, by the non-zero rule paint uses.
    pub fn contains(&self, rect: LogicalRect, p: Point) -> bool {
        match self {
            Self::Contour { scale, .. } => match self.holed(rect) {
                Some(holed) => {
                    let p = to_box(*scale, rect).inverse() * p;
                    holed.bounds.is_some_and(|b| b.contains(p)) && holed.path.contains(p)
                }
                None => self.bez(rect).contains(p),
            },
            Self::Melt(melt) => melt.traced(rect).path.contains(melt.placed(rect).inverse() * p),
        }
    }

    /// At most [`SDF_POINTS`] vertices, all `mantle_shape` holds, whatever the kind: one loop as is,
    /// or each of several closed and ended by [`SDF_BREAK`].
    pub fn sdf_polygon(&self, rect: LogicalRect) -> Vec<Point> {
        let loops = if let Self::Melt(melt) = self { melt.sdf_loops(rect) } else { self.contour_sdf(rect) };
        if loops.is_empty() {
            // Holes over the whole outline: a lone break, every edge skipped, so nothing is inside.
            return vec![SDF_BREAK];
        }
        let total: usize = loops.iter().map(Vec::len).sum();
        if let [out] = &loops[..] {
            // ponytail: past 256 at the coarsest pass, every nth vertex; upgrade by merging segments.
            return out.iter().copied().step_by(total.div_ceil(SDF_POINTS).max(1)).collect();
        }
        let fits = total + 2 * loops.len() <= SDF_POINTS;
        // Past the cap, each loop keeps four vertices, so a box keeps its corners, and its share of
        // the rest, evenly spaced: at 42 loops that is 4 vertices to share, so a long loop is coarse.
        let spare = SDF_POINTS - 6 * loops.len();
        let closed = |l: &Vec<Point>| {
            let keep = if fits { l.len() } else { l.len().min(4 + l.len() * spare / total) };
            let thin = (0..keep).map(|j| l[j * l.len() / keep]);
            thin.chain(l.first().copied()).chain([SDF_BREAK]).collect::<Vec<_>>()
        };
        loops.iter().flat_map(closed).collect()
    }

    /// Vertices cut every 3° of turn, or every 6°, 12° and so on until [`SDF_POINTS`] fit beside
    /// each loop's closing vertex and break; a loop to each contour.
    fn contour_sdf(&self, rect: LogicalRect) -> Vec<Vec<Point>> {
        let turn = |c: &CubicBez| -> f64 {
            let d = c.deriv();
            let angles = (0..=16).map(|i| d.eval(f64::from(i) / 16.0).to_vec2()).filter(|v| v.hypot2() > 0.0);
            let angles: Vec<f64> = angles.map(|v| v.atan2()).collect();
            angles.windows(2).map(|w| (w[1] - w[0] + PI).rem_euclid(TAU) - PI).map(f64::abs).sum()
        };
        let bez = self.bez(rect);
        let mut loops: Vec<(f64, &[PathEl])> =
            bez.subpaths().map(|l| (BezPath::from_vec(l.to_vec()).area().abs(), l)).collect();
        // ponytail: holes across the outline can cut it into more loops than `mantle_shape` holds;
        // the [`SDF_LOOPS`] biggest are measured, so a smaller island reads as outside and a smaller
        // hole as inside. Upgrade: a per-loop length array beside `mantle_shape`.
        if loops.len() > SDF_LOOPS {
            loops.sort_by(|a, b| b.0.total_cmp(&a.0));
            loops.truncate(SDF_LOOPS);
        }
        let loops: Vec<Vec<(CubicBez, f64)>> = loops
            .iter()
            .map(|(_, l)| kurbo::segments(l.iter().copied()).map(|s| s.to_cubic()).map(|c| (c, turn(&c))).collect())
            .collect();
        let room = if loops.len() > 1 { SDF_POINTS - 2 * loops.len() } else { SDF_POINTS };
        let mut step = 3f64.to_radians();
        loop {
            let cut = |segments: &Vec<(CubicBez, f64)>| {
                apart(segments.iter().flat_map(|&(c, turn)| {
                    let n = (turn / step).ceil().max(1.0);
                    (0..n as usize).map(move |i| c.eval(i as f64 / n))
                }))
            };
            let out: Vec<Vec<Point>> = loops.iter().map(cut).collect();
            if out.iter().map(Vec::len).sum::<usize>() <= room || step > PI {
                return out;
            }
            step *= 2.0;
        }
    }

    /// `rect` grown to hold the contour, which may reach past it.
    pub fn bounds(&self, rect: LogicalRect) -> LogicalRect {
        let b = match self {
            Self::Contour { scale, .. } => match self.holed(rect) {
                Some(holed) => match holed.bounds {
                    Some(b) => to_box(*scale, rect).transform_rect_bbox(b),
                    // Holes over the whole outline leave nothing: the box itself, not a rect at the origin.
                    None => return rect,
                },
                None => self.bez(rect).bounding_box(),
            },
            Self::Melt(melt) => melt.placed(rect).transform_rect_bbox(melt.traced(rect).bounds),
        };
        let (x0, y0) = ((b.x0 as f32).min(rect.x), (b.y0 as f32).min(rect.y));
        let (x1, y1) = ((b.x1 as f32).max(rect.x + rect.width), (b.y1 as f32).max(rect.y + rect.height));
        LogicalRect { x: x0, y: y0, width: x1 - x0, height: y1 - y0 }
    }

    /// `self` moved toward `to` by `t`, or `None` when their commands differ and the tween snaps.
    /// A point is linear in its px and its share, so one written in px and the other in `"NN%"`
    /// lerps as the two resolved against the box would, at every size.
    pub fn lerp(&self, to: &Self, t: f32) -> Option<Self> {
        match (self, to) {
            (Self::Contour { path, shares, scale, .. }, Self::Contour { path: to, shares: to_shares, .. }) => {
                let path = path.lerp(to, t)?;
                let shares = shares.iter().zip(to_shares).map(|(a, b)| [0, 1].map(|i| a[i] + (b[i] - a[i]) * t));
                Some(Self::Contour { path, shares: shares.collect(), scale: *scale, holes: Holes::default() })
            }
            (Self::Melt(a), Self::Melt(b)) => a.lerp(b, t).map(Self::Melt),
            _ => None,
        }
    }

    /// `self` drawn `k` times as large, as display scaling asks, sharing its resolved holes.
    pub fn scaled(&self, k: f32) -> Self {
        match self {
            Self::Contour { path, shares, scale, holes } => {
                Self::Contour { path: path.clone(), shares: shares.clone(), scale: scale * k, holes: holes.clone() }
            }
            Self::Melt(melt) => Self::Melt(melt.scaled(k)),
        }
    }
}

/// `points` without repeats under 0.001 px, the closing one included: a zero-length edge has no normal.
fn apart(points: impl IntoIterator<Item = Point>) -> Vec<Point> {
    let mut out: Vec<Point> = Vec::new();
    for p in points {
        if out.last().is_none_or(|last| last.distance(p) >= 1e-3) {
            out.push(p);
        }
    }
    while out.len() > 1 && out[0].distance(out[out.len() - 1]) < 1e-3 {
        out.pop();
    }
    out
}

/// Signed distance to the closed `polygon`, negative inside by even-odd: `mantle_sdf` on the CPU.
#[cfg(test)]
pub fn distance(polygon: &[Point], p: Point) -> f64 {
    let Some(&last) = polygon.last() else { return f64::INFINITY };
    let (mut nearest, mut inside, mut a) = (f64::INFINITY, false, last);
    for &b in polygon {
        if a.x.max(b.x) >= SDF_BREAK.x {
            a = b;
            continue;
        }
        let (e, w) = (b - a, p - a);
        let t = if e.hypot2() > 0.0 { (w.dot(e) / e.hypot2()).clamp(0.0, 1.0) } else { 0.0 };
        nearest = nearest.min((w - e * t).hypot2());
        // A crossing of the ray to the right of `p`.
        if (a.y <= p.y) != (b.y <= p.y) && (p.x - a.x < e.x * (p.y - a.y) / e.y) {
            inside = !inside;
        }
        a = b;
    }
    if inside { -nearest.sqrt() } else { nearest.sqrt() }
}

/// `n` px plus its `share` of a box `size`, held to [`COORD_MAX`].
pub(super) fn place(n: f32, share: [f32; 2], (w, h): (f32, f32)) -> f32 {
    (n + share[0] * w + share[1] * h).clamp(-COORD_MAX, COORD_MAX)
}

pub(super) fn closed(points: impl IntoIterator<Item = Point>) -> BezPath {
    let mut path = BezPath::new();
    for (i, p) in points.into_iter().enumerate() {
        if i == 0 { path.move_to(p) } else { path.line_to(p) }
    }
    path.close_path();
    path
}

/// The sign of the biggest loop's area, whose winding says which side of every loop is inside.
pub(super) fn winding(loops: &[Vec<Point>]) -> f64 {
    let areas = loops.iter().map(|l| closed(l.iter().copied()).area());
    areas.max_by(|a, b| a.abs().total_cmp(&b.abs())).unwrap_or(0.0).signum()
}

/// Every loop moved `by` px into the shape (out of it if negative), mitres held to four times `by`;
/// a void's loop moves away from the void. A loop of under 3 points has no edge to move along and
/// stays put, so the loops still pair with `voids`.
pub fn inset(loops: &[Vec<Point>], by: f64) -> BezPath {
    inset_loops(loops, by).into_iter().flat_map(closed).collect()
}

/// [`inset`]'s loops, each point moved from the point of `loops` at the same index.
pub fn inset_loops(loops: &[Vec<Point>], by: f64) -> Vec<Vec<Point>> {
    let side = winding(loops);
    let one = |polygon: &Vec<Point>| {
        let n = polygon.len();
        if n < 3 {
            return polygon.clone();
        }
        let normal = |i: usize| {
            let e = polygon[(i + 1) % n] - polygon[i];
            kurbo::Vec2::new(-e.y, e.x).normalize() * side
        };
        (0..n)
            .map(|i| {
                let m = (normal((i + n - 1) % n) + normal(i)) / 2.0;
                polygon[i] + m * by / m.hypot2().max(1.0 / 16.0)
            })
            .collect()
    };
    loops.iter().map(one).collect()
}

spelled!(Shape = ShapeInput);

// ponytail: 256 commands; more needs a measured `mantle_sdf` budget.
const MAX_COMMANDS: usize = 256;

impl Prop for Shape {
    type Out = Option<Rc<Shape>>;
    fn read(row: &Property, value: Option<&Value>) -> Result<Self::Out, LayoutError> {
        let name = row.name;
        let table = match value {
            None => return Ok(None),
            Some(Value::Table(table)) => table,
            Some(Value::UserData(ud)) if let Ok(frame) = ud.borrow::<Tweened<Shape>>() => {
                return Ok(Some(frame.0.clone()));
            }
            Some(value) => return Err(invalid(name, format!("expected a table, got {}", preview_for_error(value)))),
        };
        // Counted before any command is read, as `PathCommands` does.
        for (key, limit) in [("commands", MAX_COMMANDS), ("parts", super::melt::MAX_PARTS)] {
            if let Ok(Value::Table(list)) = table.get::<Value>(key) {
                input::array_len(&format!("{name}.{key}"), &list, limit)?;
            }
        }
        let commands = match ShapeInput::read(name, table)? {
            ShapeInput { commands: Some(commands), melt: None, parts: None } => commands,
            ShapeInput { commands: None, melt, parts: Some(parts) } => {
                return Ok(Some(Rc::new(Shape::Melt(Melt::read(name, melt.unwrap_or(0.0), parts)?))));
            }
            _ => return Err(invalid(name, "either `commands`, or `parts` with an optional `melt`")),
        };
        let (mut segments, mut points, mut shares) = (Vec::new(), Vec::new(), Vec::new());
        for (i, ShapeCommand { op, points: coords, hole, radius, corner_smoothing }) in commands.into_iter().enumerate()
        {
            let name = format!("{name}.commands[{}]", i + 1);
            let coordinates = match op {
                PathOp::A | PathOp::Corner => 2,
                _ => coords.len(),
            };
            for (at, coord) in coords.iter().enumerate() {
                // x then y; a radius or angle is a plain number.
                if at >= coordinates && (coord.share != 0.0 || coord.axis.is_some()) {
                    return Err(invalid(&name, "only a coordinate takes a share of the box"));
                }
                if coord.axis.is_some_and(|axis| axis != at % 2) {
                    return Err(invalid(&name, "left and right are x, top and bottom are y"));
                }
                let mut share = [0.0; 2];
                share[at % 2] = coord.share;
                shares.push(share);
            }
            let numbers = coords.iter().map(|c| c.px).collect();
            let command = PathCommand { op, points: numbers, hole, radius, corner_smoothing };
            push(&name, &mut segments, &mut points, command)?;
            shares.resize(points.len(), [0.0; 2]);
        }
        // `push` begins a contour after each `Z` and refuses `hole` past a contour's first command.
        let starts: Vec<usize> = (0..segments.len()).filter(|&i| segments[i].begins).collect();
        let ends = starts.iter().skip(1).copied().chain([segments.len()]);
        let closed = |(n, (start, end)): (usize, (usize, usize))| {
            let contour: &[Segment] = &segments[start..end];
            contour[0].op == PathOp::M
                && contour[contour.len() - 1].op == PathOp::Z
                && contour.len() >= 4
                && contour[0].hole == (n > 0)
        };
        if starts.is_empty() || !starts.iter().copied().zip(ends).enumerate().all(closed) {
            return Err(invalid(
                name,
                "one closed contour, then any holes: each an M, at least two commands, then Z; only a hole's M sets `hole = true`",
            ));
        }
        if starts.len() > SDF_LOOPS {
            return Err(invalid(name, "at most 41 holes, all `mantle_sdf` holds beside the outline"));
        }
        Ok(Some(Rc::new(Shape::Contour {
            path: PathData { segments: segments.into(), points },
            shares,
            scale: 1.0,
            holes: Holes::default(),
        })))
    }
}

/// A box with a tail 16 px wide and 8 px deep hanging from its bottom centre, its base filleted.
#[cfg(test)]
pub(crate) const TAIL: &str = r#"{ commands = {
    { op = "M", points = { "50%", 0 } },
    { op = "corner", points = { "100%", 0 }, radius = 6, corner_smoothing = 0.6 },
    { op = "corner", points = { "100%", "100%" }, radius = 6 },
    { op = "corner", points = { { from = "center", px = 8 }, "100%" }, radius = 3 },
    { op = "corner", points = { "50%", { from = "bottom", px = 8 } }, radius = 1 },
    { op = "corner", points = { { from = "50%", px = -8 }, { from = "bottom" } }, radius = 3 },
    { op = "corner", points = { 0, "100%" }, radius = 6 },
    { op = "corner", points = { 0, 0 }, radius = 6 },
    { op = "Z", points = {} },
} }"#;

#[cfg(test)]
pub(crate) fn parse(src: &str) -> Result<Option<Rc<Shape>>, LayoutError> {
    let lua = mlua::Lua::new();
    let value: Value = lua.load(src).eval().unwrap();
    Shape::read(&super::fields::paint::shape.row, Some(&value))
}

/// A 32 px box's outline, two holes that overlap and a third across the top edge, each wound as
/// it was written: the box body is at (24, 24), the overlap at (12, 11) and the straddling hole at
/// (27, 2) inside the box and (27, -2) outside it.
#[cfg(test)]
pub(crate) const PUNCHED: &str = r#"{ commands = {
    { op = "M", points = { 0, 0 } }, { op = "L", points = { "100%", 0 } },
    { op = "L", points = { "100%", "100%" } }, { op = "L", points = { 0, "100%" } }, { op = "Z", points = {} },
    { op = "M", points = { 4, 4 }, hole = true }, { op = "L", points = { 14, 4 } },
    { op = "L", points = { 14, 14 } }, { op = "L", points = { 4, 14 } }, { op = "Z", points = {} },
    { op = "M", points = { 10, 8 }, hole = true }, { op = "L", points = { 10, 18 } },
    { op = "L", points = { 20, 18 } }, { op = "L", points = { 20, 8 } }, { op = "Z", points = {} },
    { op = "M", points = { 24, -4 }, hole = true }, { op = "L", points = { 30, -4 } },
    { op = "L", points = { 30, 6 } }, { op = "L", points = { 24, 6 } }, { op = "Z", points = {} },
} }"#;

/// [`TAIL`], parsed.
#[cfg(test)]
pub(crate) fn tail() -> Rc<Shape> {
    parse(TAIL).unwrap().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(w: f32, h: f32) -> LogicalRect {
        LogicalRect { x: 0.0, y: 0.0, width: w, height: h }
    }

    /// Every point form resolves against the box it is painted on, so the tail stays centred and
    /// 8 px deep at any size, and reaches past the box.
    #[test]
    fn points_follow_the_box_size() {
        let tail = tail();
        for (w, h) in [(32.0, 32.0), (100.0, 50.0)] {
            let b = tail.bounds(at(w, h));
            assert_eq!((b.x, b.y, b.width), (0.0, 0.0, w));
            assert!((b.height - (h + 8.0)).abs() < 0.5, "{b:?}");
            assert_eq!(tail.bez(at(w, h)).elements()[0], PathEl::MoveTo(Point::new(f64::from(w) / 2.0, 0.0)));
            let inside =
                |x: f32, y: f32| distance(&tail.polygon(at(w, h), 0.25)[0], Point::new(x.into(), y.into())) < 0.0;
            assert!(inside(w / 2.0, h + 4.0) && !inside(w / 2.0 - 7.0, h + 4.0), "the tail at {w}x{h}");
            assert!(!inside(0.5, 0.5), "a rounded corner");
        }
        let quarter = parse(
            r#"{ commands = { { op = "M", points = { { from = "25%", px = 2 }, 0 } },
            { op = "L", points = { "100%", { from = "center", px = -1 } } }, { op = "L", points = { 0, 9 } },
            { op = "Z", points = {} } } }"#,
        )
        .unwrap()
        .unwrap();
        let bez = quarter.bez(LogicalRect { x: 10.0, y: 10.0, width: 40.0, height: 20.0 });
        assert_eq!(
            bez.elements()[..2],
            [PathEl::MoveTo(Point::new(22.0, 10.0)), PathEl::LineTo(Point::new(50.0, 19.0))]
        );

        // A tween between two contours is halfway at 0.5, from px to a share of the box too.
        let corner = |x: &str, y: u32| {
            parse(&format!(
                "{{ commands = {{ {{ op = 'M', points = {{ 0, 0 }} }}, {{ op = 'L', points = {{ {x}, {y} }} }}, \
                 {{ op = 'L', points = {{ 0, {y} }} }}, {{ op = 'Z', points = {{}} }} }} }}"
            ))
            .unwrap()
            .unwrap()
        };
        let mid = corner("40", 10).lerp(&corner("'100%'", 30), 0.5).unwrap().bounds(at(10.0, 10.0));
        assert_eq!((mid.x, mid.y, mid.width, mid.height), (0.0, 0.0, 25.0, 20.0));
    }

    /// Holes subtract their union: where two overlap, and where one crosses the outline, paint's
    /// contours, hit testing and `mantle_sdf` all leave the whole hole empty.
    #[test]
    fn overlapping_and_straddling_holes_leave_their_union_empty() {
        let card = parse(PUNCHED).unwrap().unwrap();
        let rect = at(32.0, 32.0);
        let (loops, voids) = (card.polygon(rect, 0.25), card.voids(rect));
        assert_eq!(loops.len(), voids.len());
        let sdf = card.sdf_polygon(rect);
        for (x, y, inside) in [
            (24.0, 24.0, true),
            (2.0, 2.0, true),
            (12.0, 11.0, false),
            (27.0, 2.0, false),
            (27.0, -2.0, false),
            (8.0, 8.0, false),
        ] {
            let p = Point::new(x, y);
            assert_eq!(card.contains(rect, p), inside, "contains ({x}, {y})");
            assert_eq!(distance(&sdf, p) < 0.0, inside, "mantle_sdf ({x}, {y})");
        }
    }

    /// An outline and 41 holes is all `mantle_sdf` holds and all the parser takes: every loop closes
    /// on itself and ends with a break. Past the vertex cap a long loop takes its share of the
    /// rest, which fills the cap.
    #[test]
    fn a_holed_contour_past_the_vertex_cap_keeps_every_loop() {
        // An outline with `arcs` full circles along its top, then `holes` round holes.
        let card = |arcs: u32, holes: u32| {
            let arcs: String =
                (0..arcs).map(|i| format!("{{ op = 'A', points = {{ {}, 0, 4, 0, 360 }} }},", 10 * i + 5)).collect();
            let holes: String = (0..holes)
                .map(|i| {
                    let (x, r) = (10 * i + 5, 10 * i + 8);
                    format!(
                        "{{ op = 'M', points = {{ {r}, 12 }}, hole = true }}, {{ op = 'A', points = {{ {x}, 12, 3, 0, 360 }} }}, \
                         {{ op = 'L', points = {{ {r}, 12 }} }}, {{ op = 'Z', points = {{}} }},"
                    )
                })
                .collect();
            parse(&format!(
                "{{ commands = {{ {{ op = 'M', points = {{ 0, 0 }} }}, {arcs} {{ op = 'L', points = {{ '100%', 0 }} }}, \
                 {{ op = 'L', points = {{ '100%', '100%' }} }}, {{ op = 'L', points = {{ 0, '100%' }} }}, \
                 {{ op = 'Z', points = {{}} }}, {holes} }} }}"
            ))
            .map(|shape| shape.unwrap().sdf_polygon(at(640.0, 24.0)))
        };
        let err = card(0, 42).unwrap_err().to_string();
        assert!(err.contains("41 holes"), "{err}");
        let sdf = card(0, 41).unwrap();
        let loops: Vec<_> = sdf.split(|p| *p == SDF_BREAK).collect();
        assert_eq!(loops.len(), 43, "42 loops, each ended by a break");
        assert!(loops[..42].iter().all(|l| l.len() >= 5 && l[0] == l[l.len() - 1]), "{loops:?}");
        assert_eq!(loops[42], [], "nothing past the last break");
        assert!(distance(&sdf, Point::new(5.0, 12.0)) > 0.0 && distance(&sdf, Point::new(5.0, 3.0)) < 0.0);
        let long = card(60, 30).unwrap().len();
        assert!(long <= SDF_POINTS, "{long} vertices");
        assert!(long > SDF_POINTS - 32, "{long} vertices leave the cap unspent");
    }
}
