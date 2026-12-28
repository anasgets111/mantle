//! The resolved tree's node and the layout style parsed beside it.

use super::*;
use crate::layout::node;

#[cfg(test)]
impl ResolvedNode {
    /// A visible, unpainted node built by hand in a test, id 0; the test sets any other field.
    pub(crate) fn test(
        kind: &'static str,
        (x, y, width, height): (f32, f32, f32, f32),
        children: Vec<ResolvedNode>,
    ) -> Self {
        ResolvedNode {
            allocated_axes: (false, false),
            id: NodeId::test(0),
            kind,
            rect: LogicalRect { x, y, width, height },
            margin: EdgeInsets::default(),
            scrolled: 0.0,
            field_top: None,
            layout_style: std::rc::Rc::new(LayoutStyle::parse(&PropMap::default()).unwrap()),
            taffy: None,
            visible: true,
            opacity: 1.0,
            z: 0.0,
            transform: node::Transform::default(),
            compositor_blur: false,
            properties: std::rc::Rc::default(),
            paint: None,
            mask_target: None,
            displayed_source: None,
            dissolve: None,
            children,
            tweens: Vec::new(),
            move_spec: None,
            movement: None,
            leaving: false,
            list_memo: None,
            child_table: None,
            resolve_memo: None,
            subtree: None,
            site: None,
        }
    }

    /// This node with `clip` set, painting as a box if it did not already.
    pub(crate) fn with_clip(mut self, shape: node::ClipShape) -> Self {
        match &mut self.paint {
            Some(PaintStyle::Box { clip, .. }) => *clip = shape,
            paint => {
                *paint = Some(PaintStyle::Box {
                    background: Vec::new(),
                    radius: Default::default(),
                    border: Default::default(),
                    widths: Default::default(),
                    clip: shape,
                    mask: None,
                    ring: None,
                    dash: Default::default(),
                })
            }
        }
        self
    }

    /// This node with the raw property `key` set.
    pub(crate) fn with(mut self, key: &'static str, value: Value) -> Self {
        std::rc::Rc::make_mut(&mut self.properties).insert(key, value);
        self
    }

    /// This node with `padding` on every edge.
    pub(crate) fn with_padding(mut self, padding: f64) -> Self {
        let props = PropMap::from_iter([("padding", Value::Number(padding))]);
        self.layout_style = std::rc::Rc::new(LayoutStyle::parse(&props).unwrap());
        self
    }
}

/// Geometry parsed once per node/pass. A resolved table's `__index` still runs on each access, so
/// this is separate from reading a `Signal`: one read per field is what keeps a child's margin one
/// answer for the measure and the placement. The parent parses a
/// child before recursing because it needs the margin and size for the solver (ADR-0077); ignored
/// fields are still validated so a later kind change cannot hide a malformed property (ADR-0068).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LayoutStyle {
    pub(super) margin: EdgeInsets,
    pub(super) padding: EdgeInsets,
    pub(super) width_mode: SizeMode,
    pub(super) height_mode: SizeMode,
    /// Ceilings for `Content` growth; overflow goes to `scroll`.
    pub(super) max_width: Option<f32>,
    pub(super) max_height: Option<f32>,
    /// Floors for `Content` growth; a declared one replaces taffy's disabled automatic minimum.
    pub(super) min_width: Option<f32>,
    pub(super) min_height: Option<f32>,
    pub(super) align_h: Align,
    pub(super) align_v: Align,
    pub(super) column_span: u16,
    pub(super) row_span: u16,
    pub(super) spacing: f32,
    pub(super) homogeneous: bool,
    pub(super) line_spacing: f32,
    pub(super) visible: bool,
    pub(super) opacity: f32,
    pub(super) z: f32,
    pub(super) transform: node::Transform,
    pub(super) compositor_blur: bool,
    /// This node's own `shadows` and `effect.blur` (ADR-0254), over its whole painted subtree.
    pub(crate) effect: node::Effect,
    /// `focus_ring`: keyboard control focus outlines this node.
    pub(crate) focus_ring: bool,
    /// The room a windowed `list` holds before and after this, its first or last shown item, for
    /// the items it did not build: solver margin along the list's axis (ADR-0374).
    pub(super) window: (f32, f32),
}

impl LayoutStyle {
    /// The one parse of one node's geometry for one pass. `properties` must already be a
    /// [`node::resolve_declared`] result: this reads values, it does not resolve signals.
    pub(super) fn parse(properties: &PropMap) -> Result<Self, LayoutError> {
        // Validated and not kept: the pointer path reads the name back off `properties` when it
        // needs it (`layout::hit::cursor_under`), and a pass is the place a misspelling fails.
        use node::fields::{common, flow, flow_layout, paint};
        common::cursor.read(properties)?;
        common::accessible_name.read(properties)?;
        let focus_ring = common::focus_ring.read(properties)?;
        Ok(Self {
            focus_ring,
            margin: common::margin.read(properties)?,
            padding: common::padding.read(properties)?,
            width_mode: common::width.read(properties)?,
            height_mode: common::height.read(properties)?,
            max_width: common::max_width.read(properties)?,
            max_height: common::max_height.read(properties)?,
            min_width: common::min_width.read(properties)?,
            min_height: common::min_height.read(properties)?,
            align_h: common::align_h.read(properties)?,
            align_v: common::align_v.read(properties)?,
            column_span: common::column_span.read(properties)?,
            row_span: common::row_span.read(properties)?,
            // `row`/`column`'s row; a `list`'s agrees, and no other kind has one.
            spacing: flow::spacing.read(properties)?,
            homogeneous: flow_layout::homogeneous.read(properties)?,
            line_spacing: flow_layout::line_spacing.read(properties)?,
            visible: common::visible.read(properties)?,
            opacity: common::opacity.read(properties)?,
            // -0.0 would sort below its z = 0 siblings.
            z: common::z.read(properties)? + 0.0,
            transform: crate::layout::node::parse_transform(properties)?,
            compositor_blur: paint::compositor_blur.read(properties)?,
            effect: crate::layout::node::parse_effect(properties)?,
            window: (0.0, 0.0),
        })
    }
}

/// Bottom-up summary of a skippable subtree (#155): `(verified_stamp, cells, boxed)`.
pub(crate) type SubtreeMemo = (u64, std::rc::Rc<[crate::lua::signal::CellId]>, bool);

/// The one node type: what a pass produces, what [`Scene`] retains for the next reconcile, and
/// what every reader borrows. Geometry, parsed paint, and the resolved property map retained for
/// `hover`, callbacks, and surface specs (`wayland::surface::apply_resolved_state` re-derives
/// those at configure cadence).
///
/// `Clone` exists for `Scene::apply`'s rollback snapshot. Readers take `&` from `Scene::surface`;
/// nothing outside this module builds one.
///
/// `resolve_declared` ran over this node's declared map (the memo's `read`) exactly once, so this
/// snapshot lets later readers take values without resolving anything. `properties` holds resolved
/// values, never a `Signal` handle. Structural keys are copied raw by `node::is_structural_property`,
/// whose parsers reject signals.
///
/// ponytail: absent and nil are one state here (`node::resolve_declared` omits a key whose
/// signal resolved to `Value::Nil`, ADR-0044 decision 1's amendment), so a paint-only property
/// bound to a still-unresolved capability signal reads as its parser's default. Upgrade path: a
/// third state, `Value::Nil` retained as "bound but unresolved".
#[derive(Debug, Clone)]
pub struct ResolvedNode {
    /// Surface axes allocated by its role and anchors, kept across animation ticks.
    pub(crate) allocated_axes: (bool, bool),
    /// Cached for layout ticks; a pass replaces it after resolving properties.
    pub(crate) layout_style: std::rc::Rc<LayoutStyle>,
    /// The solver node. `Some` only for a node of the instance's cached tree.
    pub(crate) taffy: Option<taffy::NodeId>,
    /// The identity its retained counterpart was reconciled under, carried so a later reader can
    /// say "this node, again" across passes. Stable by construction: a pass keeps the
    /// retained node's id and only allocates when there was nothing to match, so an id survives
    /// the node moving, resizing, or gaining siblings ahead of it (ADR-0099).
    ///
    /// Not addressable from Lua and not the `id` property, which is a reconciliation *hint*
    /// a config writes and this is the answer the engine reached.
    pub id: NodeId,
    pub kind: &'static str,
    pub rect: LogicalRect,
    /// This node's own margin, kept because a parent measures its children's footprint after they
    /// are built ([`extent_along`]).
    ///
    /// [`extent_along`]: scroll::extent_along
    pub margin: EdgeInsets,
    /// The scroll offset its children carry, so a wheel moves them on from it without a pass.
    pub(crate) scrolled: f32,
    /// A `multiline` field's [`field::FieldTop`]: the text `scrolled` keeps at its top.
    pub(crate) field_top: Option<Box<field::FieldTop>>,
    pub visible: bool,
    /// This node's own `opacity`, before any ancestor's. `layout::paint::build_node` multiplies
    /// the chain descending, the same way it intersects a clip, so a panel fades with everything
    /// in it from one property. 1.0 is the default and contributes nothing.
    pub opacity: f32,
    /// Paint and hit order among siblings (ADR-0259); [`Self::painted_children`] reads it.
    pub z: f32,
    /// This node's own paint-only affine (ADR-0149), applied about its box after layout; `rect`
    /// and everything the solver produced are untransformed. `layout::paint` composes it down
    /// the subtree, `layout::hit` maps the pointer back through its inverse.
    pub transform: node::Transform,
    /// This node asked for the desktop behind it to be blurred (`compositor_blur`, ADR-0195).
    /// `layout::blur_regions` turns every one of these in a surface into the one region the
    /// compositor is given; nothing else reads it, and a compositor without the protocol ignores the
    /// lot.
    pub compositor_blur: bool,
    /// Shared with the rollback copy until a tween writes it.
    pub properties: std::rc::Rc<PropMap>,
    /// This node's paint properties, parsed here rather than by `layout::paint` on every frame
    /// (`node::paint_style`'s module doc comment says why). `None` for a kind that draws nothing.
    pub paint: Option<PaintStyle>,
    /// Resolved while Lua is live; paint and input never inspect a Lua id string.
    pub(crate) mask_target: Option<NodeId>,
    /// The `source` this node last had a texture for, for an `image` declaring `retain`
    /// (ADR-0180). `layout::paint` draws it while a newly named source is still decoding, so the
    /// node holds its last picture instead of going blank; [`Scene::note_drawn_images`] moves it
    /// forward as paint proves it has each texture. `None` for every other kind, and until the
    /// first source is drawn.
    pub displayed_source: Option<String>,
    /// The cross-dissolve this `image` is in the middle of (ADR-0181), from the source it was
    /// covering the gap with to the one `displayed_source` has just moved to. `None` whenever the
    /// node is showing one picture, which is nearly always.
    pub dissolve: Option<Box<Dissolve>>,
    pub children: Vec<ResolvedNode>,
    /// Properties in flight between two resolved targets (ADR-0145). `properties` holds what is
    /// displayed this frame, each tween the target it is heading for; `Scene::tick` advances them
    /// between passes and `node::retarget` reconciles them against the next pass's values.
    pub tweens: Vec<Tween>,
    /// Parsed `animate.move`, kept when a resolve memo skips the node.
    pub(crate) move_spec: Option<Box<MoveSpec>>,
    /// Paint displacement from the last matched position to this pass's laid-out rect.
    pub(crate) movement: Option<Box<MoveTween>>,
    /// The tree no longer holds this node; it stays, at the rect it last had, while its
    /// `animate.exit` tweens run (ADR-0150). Out of flow (siblings have already closed over its
    /// slot) and out of reach (no hit, no input region, no geometry), painted after its live
    /// siblings until the last tween ends, when the next pass drops it.
    pub leaving: bool,
    /// What a `list` built its items from, so a pass that finds it unchanged keeps them.
    pub list_memo: Option<Box<node::ListMemo>>,
    /// What its `children` or `child` table last read as, so a pass holding the same table skips
    /// reading it again.
    pub child_table: Option<children::ChildTable>,
    /// What `properties` were resolved from, so a pass that finds it unchanged keeps them. Shared,
    /// so the rollback copy of the tree does not copy the raw values it holds.
    pub resolve_memo: Option<std::rc::Rc<ResolveMemo>>,
    /// `Some` when this subtree can be skipped whole while none of its cells is written (#155).
    pub(crate) subtree: Option<SubtreeMemo>,
    /// The line that built it, so a pass can tell a re-render from a different node taking its place.
    pub(crate) site: Option<Site>,
}

impl ResolvedNode {
    /// This field's `initial_text` now, `""` when unset, not a string or not settable. A signal is
    /// read now, not as of the last resolve, which a write alone never repeats (the seed read does
    /// not subscribe).
    pub(crate) fn current_initial_text(&self, lua: &Lua) -> String {
        let text = match self.resolve_memo.as_ref().and_then(|memo| node::signal_at(memo.raw(), "initial_text")) {
            Some(signal) => match crate::lua::signal::untracked(lua, || signal.get_value(lua)) {
                Ok(Value::String(text)) => text.to_string_lossy(),
                _ => String::new(),
            },
            None => node::fields::textfield::initial_text.read(&self.properties).unwrap_or_default(),
        };
        let multiline = matches!(self.paint, Some(node::PaintStyle::TextField { multiline: Some(_), .. }));
        if crate::lua::focus::is_settable(&text, multiline) {
            return text;
        }
        shared::warn!("`initial_text` takes at most 64 KiB without control characters; autofocus starts empty");
        String::new()
    }

    /// The `focus_target` name this node is bound to.
    pub(crate) fn focus_target(&self) -> Option<String> {
        node::fields::common::focus_target.read(&self.properties).ok().flatten()
    }

    /// A disabled `textfield` takes no keyboard focus of either kind.
    pub(crate) fn is_disabled_field(&self) -> bool {
        matches!(self.paint, Some(node::PaintStyle::TextField { disabled: true, .. }))
    }

    pub(crate) fn paint_matrix(&self, rect: LogicalRect) -> Option<node::Affine> {
        if self.transform.is_identity() && self.movement.is_none() {
            return None;
        }
        let mut matrix = self.transform.matrix(rect);
        if let Some(movement) = self.movement.as_ref() {
            matrix[4] += movement.offset.0;
            matrix[5] += movement.offset.1;
        }
        Some(matrix)
    }

    /// This node as laid out, on its own at the origin: neither its transform nor a running move applies.
    pub(crate) fn alone(&self) -> Self {
        let rect = LogicalRect { x: 0.0, y: 0.0, ..self.rect };
        Self { rect, transform: node::Transform::default(), movement: None, ..self.clone() }
    }

    pub(super) fn freeze_move_for_exit(&mut self) {
        if let Some(movement) = self.movement.take() {
            self.rect.x += movement.offset.0;
            self.rect.y += movement.offset.1;
        }
        self.children.iter_mut().for_each(Self::freeze_move_for_exit);
    }

    /// Visible and laid out this pass: what a flow measures and a reader may address. A leaving
    /// node is visible and neither.
    pub(in crate::layout) fn in_flow(&self) -> bool {
        self.visible && !self.leaving
    }

    /// The node's box in surface coordinates, given the absolute origin of its parent.
    pub(crate) fn at(&self, origin_x: f32, origin_y: f32) -> LogicalRect {
        LogicalRect { x: origin_x + self.rect.x, y: origin_y + self.rect.y, ..self.rect }
    }

    /// `border_box` less this node's `padding`: where a `text` or `textfield` lays out its glyphs.
    pub(crate) fn content_box(&self, border_box: LogicalRect) -> LogicalRect {
        let pad = self.layout_style.padding;
        LogicalRect {
            x: border_box.x + pad.left,
            y: border_box.y + pad.top,
            width: (border_box.width - pad.horizontal()).max(0.0),
            height: (border_box.height - pad.vertical()).max(0.0),
        }
    }

    /// Whether children are cut to this box; paint, hit testing and regions all ask here (ADR-0328).
    /// A mask composites through the box, so it cuts whatever `clip` says.
    pub(in crate::layout) fn clips_children(&self) -> bool {
        match &self.paint {
            Some(PaintStyle::Box { clip, mask, .. }) => *clip != node::ClipShape::None || mask.is_some(),
            None => false,
            Some(_) => true,
        }
    }

    /// The mask stays owned, reconciled and laid out among these children, but only paints as alpha.
    pub(crate) fn mask_child(&self) -> Option<&ResolvedNode> {
        self.children.iter().find(|child| Some(child.id) == self.mask_target)
    }

    /// Input, accessibility and compositor regions exclude the mask and a field's `mask_slots`, while
    /// lifetime walks retain all children.
    pub(crate) fn content_children(&self) -> impl DoubleEndedIterator<Item = &ResolvedNode> {
        let mask = self.mask_target;
        self.children.iter().filter(move |child| self.kind != "textfield" && Some(child.id) != mask)
    }

    /// Children bottom to top: ascending `z`, declaration order among equals (ADR-0259).
    /// Allocates only when `z` reorders something.
    pub(in crate::layout) fn painted_children(&self) -> impl DoubleEndedIterator<Item = &ResolvedNode> {
        let sorted = self.children.is_sorted_by(|a, b| a.z <= b.z);
        let mut resorted: Vec<&ResolvedNode> = if sorted { Vec::new() } else { self.content_children().collect() };
        resorted.sort_by(|a, b| a.z.total_cmp(&b.z));
        self.content_children().filter(move |_| sorted).chain(resorted)
    }

    /// Whether the pointer can land on this node: its own `hittable`, else `inherited` from the parent.
    pub fn hittable(&self, inherited: bool) -> bool {
        match self.properties.get("hittable") {
            Some(Value::Boolean(own)) => *own,
            _ => inherited,
        }
    }

    /// A node with `submits_secure = true` or a pointer handler (ADR-0214).
    pub fn takes_pointer(&self) -> bool {
        matches!(self.properties.get("submits_secure"), Some(Value::Boolean(true)))
            || ["on_click", "on_double_click", "on_press", "on_drag", "on_drag_out", "on_wheel", "on_wheel_x"]
                .iter()
                .any(|handler| matches!(self.properties.get(*handler), Some(Value::Function(_))))
    }

    /// [`Self::takes_pointer`] or `on_drop`: what claims input region, since a drag reaches only that.
    /// A drop target alone keeps the arrow cursor.
    pub fn takes_input(&self) -> bool {
        self.takes_pointer() || matches!(self.properties.get("on_drop"), Some(Value::Function(_)))
    }

    /// Whether this node draws solid content that claims its box for input regions and hit testing:
    /// a box with a `background` (`#00000000` included), non-zero `border_width` or backdrop effect,
    /// a filled or stroked `path` with a drawing segment, or any painted leaf (`text`, `icon`,
    /// `image`, `capture`, `textfield`). A transparent container and a `shader` (ADR-0253) claim
    /// nothing without an input property.
    pub fn paints_solid(&self) -> bool {
        match &self.paint {
            Some(PaintStyle::Box { background, widths, .. }) => {
                !background.is_empty()
                    || [widths.top, widths.right, widths.bottom, widths.left].iter().any(|w| *w > 0.0)
                    || self.layout_style.effect.paints_backdrop()
            }
            Some(PaintStyle::Path(path)) => {
                (path.fill.is_some() || path.stroke.is_some() && path.stroke_width > 0.0)
                    && path
                        .commands
                        .segments
                        .iter()
                        .any(|segment| !matches!(segment.op, node::PathOp::M | node::PathOp::Z))
            }
            // Its alpha is the GPU's to know; a config gives it a pointer handler for a hit area (ADR-0253).
            Some(PaintStyle::Shader { .. }) | None => false,
            Some(_) => true,
        }
    }

    /// Whether this node's own `animate` tweens or `move` are running, not its children's.
    pub(in crate::layout) fn tweening(&self) -> bool {
        self.tweens.iter().any(|tween| !tween.resting) || self.movement.is_some()
    }

    /// Whether any visible node in this tree is mid-tween, which selects the trees `Scene::tick`
    /// advances. A hidden node's subtree is frozen (ADR-0124), tweens included, so they do not
    /// count: they wait there and the thaw's resolve settles them.
    pub fn animating(&self) -> bool {
        self.visible
            && (self.tweening() || self.dissolve.is_some() || self.children.iter().any(ResolvedNode::animating))
    }

    /// [`animating`](Self::animating) less the tweens that hold one value from `now`: only those
    /// ask for frame callbacks. `hold` takes the earliest instant a holding tween moves again, which
    /// is meaningful only when this answers `false`.
    ///
    /// `typing` is the masked field with the keyboard. In any other a `mask_slots` `filled` or `cursor`
    /// shows nothing, and in an unmasked one no slot does, so their tweens ask for none.
    pub fn needs_frames(
        &self,
        now: std::time::Instant,
        hold: &mut Option<std::time::Instant>,
        typing: Option<NodeId>,
    ) -> bool {
        self.frames_wanted(now, hold, typing, (0, 0), false)
    }

    /// [`needs_frames`](Self::needs_frames) without the last `skip.1` children of each node `skip.0` levels
    /// down.
    fn frames_wanted(
        &self,
        now: std::time::Instant,
        hold: &mut Option<std::time::Instant>,
        typing: Option<NodeId>,
        skip: (u32, usize),
        unseen: bool,
    ) -> bool {
        // Nothing under a resting `opacity = 0` shows, so an endless paint-only loop waits for a pass to fade it in.
        let mut running = self.tweens.iter().filter(|tween| !tween.resting);
        let unseen = unseen || self.opacity <= 0.0 && running.all(|tween| tween.property != "opacity");
        let idles = |tween: &&node::Tween| unseen && tween.endless() && node::is_paint_only(tween.property);
        let mut wants = |until: Option<std::time::Instant>| match until {
            Some(at) => {
                *hold = Some(hold.map_or(at, |held| held.min(at)));
                false
            }
            None => true,
        };
        let (level, last) = match &self.paint {
            Some(PaintStyle::TextField { slots: Some(slots), masked, .. }) if typing != Some(self.id) => {
                // field > layout > `empty`, which ends in its `filled` and `cursor`.
                if *masked { (2, 1 + usize::from(slots.cursor)) } else { (0, 1) }
            }
            _ => skip,
        };
        let (shown, below) = if level == 0 {
            (self.children.len().saturating_sub(last), (0, 0))
        } else {
            (self.children.len(), (level - 1, last))
        };
        self.visible
            && (self.movement.as_ref().is_some_and(|movement| wants(movement.holds_until(now)))
                || self.dissolve.is_some()
                || self
                    .tweens
                    .iter()
                    .filter(|tween| !tween.resting && !idles(tween))
                    .any(|tween| wants(tween.holds_until(now)))
                || self.children[..shown].iter().any(|child| child.frames_wanted(now, hold, typing, below, unseen)))
    }

    /// Whether every tween still running in this tree moves a paint-only property, which is what
    /// lets [`Scene::tick`] advance it in place instead of laying it out again
    /// (`node::is_paint_only`).
    ///
    /// A hidden subtree answers `true` because nothing advances it either way: it is frozen
    /// (ADR-0124) and `animating` does not count it. A leaving node answers `false` whatever its
    /// exit moves, because the end of that exit drops the node, and changing the shape of the tree
    /// is `prepare_retained`'s to do (ADR-0150).
    pub(super) fn tick_is_paint_only(&self) -> bool {
        if !self.visible {
            return true;
        }
        // The dissolve is not tested: all it moves is the alpha the incoming source is drawn at,
        // which is as paint-only as a property gets.
        !self.leaving
            && self.tweens.iter().all(|tween| tween.resting || node::is_paint_only(tween.property))
            && self.children.iter().all(ResolvedNode::tick_is_paint_only)
    }

    /// Its length along `axis`, margins included: what it takes in a flow along `axis`.
    pub(super) fn extent_on(&self, axis: MainAxis) -> f32 {
        match axis {
            MainAxis::Horizontal => self.rect.width + self.margin.horizontal(),
            MainAxis::Vertical => self.rect.height + self.margin.vertical(),
        }
    }
}

/// Whether a node with `id` is still under `root` outside mask subtrees, visible or not. The question a held
/// draft asks of the tree it was typed into (ADR-0108): identity, not geometry, so a field that
/// moved is still found and one that was removed is not.
///
/// A leaving node is not found, nor anything under it. The tree has already dropped it and only
/// its exit is still playing (ADR-0150), so a field inside one has nowhere to show a draft and its
/// callbacks belong to a subtree that is gone -- which is the removal this answers `false` for.
pub fn contains_node(root: &ResolvedNode, id: crate::layout::scene::NodeId) -> bool {
    !root.leaving && (root.id == id || root.content_children().any(|child| contains_node(child, id)))
}

pub fn path_to_node(root: &ResolvedNode, id: crate::layout::scene::NodeId) -> Option<Vec<&ResolvedNode>> {
    fn walk<'a>(node: &'a ResolvedNode, id: crate::layout::scene::NodeId, path: &mut Vec<&'a ResolvedNode>) -> bool {
        if !node.in_flow() {
            return false;
        }
        path.push(node);
        if node.id == id || node.content_children().any(|child| walk(child, id, path)) {
            return true;
        }
        path.pop();
        false
    }
    let mut path = Vec::new();
    walk(root, id, &mut path).then_some(path)
}
