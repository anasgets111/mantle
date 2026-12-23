//! Shared `TrackedRole`/`TrackedSurface`/`MapState` bookkeeping and the create/destroy/(un)map
//! lifecycle. Role-specific behavior is in `layer`, `xdg_shell`, and `lock`.

use shared::{debug, error, warn};

use super::*;
use crate::geometry::PhysicalRect;
use wayland_protocols::ext::background_effect::v1::client::ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1;
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1;

mod paint;
mod picture;
mod resolved;

pub use paint::RepaintSplit;
pub(super) use picture::DragPicture;

/// A surface bound to shared EGL after its first configure. Field order is load-bearing:
/// wayland-egl requires `WlEglSurface` to outlive the EGL surface, and Rust drops top to bottom;
/// `khronos_egl::Surface` has no `Drop`, so [`App::destroy_surface_by_id`] destroys it explicitly.
pub(super) struct BoundSurface {
    pub(super) egl_surface: EglSurface,
    native_window: WlEglSurface,
    size: (u32, u32),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct PaintKey {
    physical: (u32, u32),
    scale_120: u32,
    logical: (u32, u32),
    /// A face loaded since the last paint can fill what it drew as boxes, though a list holds text
    /// rather than glyphs and so shows no damage (#55).
    fonts: u64,
}

/// Logs a bind-time failure; `surface_id` is `"{id}@{output}"` (ADR-0038).
pub(super) fn log_bind_failure(surface_id: &str, stage: &str, err: impl std::fmt::Display) {
    error!("{surface_id}: {stage} failed: {err}");
}
fn log_invalid_re_resolve(surface_id: &str, role: &str, err: impl std::fmt::Display) {
    warn!("{surface_id}: re-resolved {role} properties are invalid, keeping the last applied ones: {err}");
}
/// The `visible` state. Three states are required because showing commits without a buffer and
/// waits for configure before drawing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MapState {
    /// `visible` is false: either no buffer was attached yet, or the role object was destroyed
    /// (ADR-0088, ADR-0049 decision 1). Nothing may be painted here; a panel may have no
    /// `wl_surface` left to paint onto (see [`App::drop_role_object`]).
    Unmapped,
    /// The map commit is out; configure has not arrived.
    AwaitingConfigure,
    /// Configured; [`App::paint_surface`] may attach a buffer, and `swap_buffers` commits state.
    Mapped,
}
/// A tracked `wl_surface`'s role and last-applied spec (ADR-0040 decision 1). One enum keeps
/// EGL, paint and input paths on the shared `App::surfaces` index. Role objects exist only
/// while shown (ADR-0049 decision 1, ADR-0088), hence the `Option`s.
pub(super) enum TrackedRole {
    Panel {
        /// `None` after `visible = false`; ADR-0038's null-buffer remap was retained originally,
        /// but niri does not honor it. Wire trace: remap commit, configure, ack, and buffer attach
        /// all follow the spec, yet the surface never returns. A notification's first display and
        /// every later one were invisible; reopening a hidden bar stayed blank (ADR-0088).
        layer: Option<LayerSurface>,
        /// Instance output, reused by [`App::show_panel`] (ADR-0038 decision 3). `None` for
        /// `output = "active"`, whose every show lets the compositor pick (ADR-0246).
        output: Option<wl_output::WlOutput>,
        /// `layer::spec_update`'s diff baseline and the spec used by
        /// [`App::apply_exclusive_zone`] after configure (ADR-0038 decision 2).
        spec: PanelSpec,
        /// Output logical size for `SizeMode::Percent`. Do not use `SurfaceInstance::available`:
        /// `set_instance_size` replaces it with the compositor size, which would shrink a panel on
        /// every push. Panel-only; a window has no `width`/`height`.
        output_size: layout::LogicalSize,
        /// The box the last layout pass solved for this surface's root, which is what a `Content`
        /// axis asks `set_size` for (`layer::layer_size_for`). Written by
        /// [`App::apply_resolved_state`] on every pass, whether or not a `LayerSurface` exists, so
        /// that [`App::show_panel`] rebuilds a hidden panel at the size the pass showing it
        /// measured. Zero until a pass has one: an invisible root resolves to no geometry at all.
        measured: layout::LogicalSize,
        /// The last pair actually sent to `zwlr_layer_surface_v1::set_size`, and
        /// `layer::spec_update`'s size baseline. Re-deriving it from the applied spec would
        /// compare two specs against one measurement and miss the case the measurement exists for:
        /// content that grew under a spec that did not change at all. `(0, 0)` while no layer
        /// object has been built.
        requested: (u32, u32),
        /// `App::output_epoch` when the layer object was last built, and whether the compositor
        /// closed it before its first configure under those same outputs: `show_panel` waits for
        /// the next output change rather than recreating it on every pass.
        built_epoch: u64,
        refused: bool,
    },
    Window {
        /// `None` when hidden: no `xdg_toplevel`, `xdg_surface`, or `wl_surface` exists
        /// (ADR-0049 decision 1).
        window: Option<Window>,
        /// `xdg_shell::window::window_update` baseline, retained while hidden so [`App::show_window`] uses
        /// the last re-resolved spec.
        spec: WindowSpec,
        /// The window geometry size the last configure settled on, without `geometry_inset`.
        geometry: (u32, u32),
        /// Whether missing `xdg_wm_base` was already logged for this visible run; cleared on
        /// role teardown or `visible = false`.
        refusal_logged: bool,
    },
    Popup {
        /// `None` when hidden. `get_popup` consumes `xdg_positioner`, so every open builds a fresh
        /// positioner, `wl_surface`, and `xdg_popup` (ADR-0049).
        popup: Option<Popup>,
        /// Exact instance id of the parent surface this live popup was rooted under, or `None`
        /// while hidden.
        parent_id: Option<String>,
        /// Whole spec for the next open; `xdg_positioner` fields are consumed at creation, so no
        /// live diff exists.
        spec: PopupSpec,
        /// The size the next open asks the positioner for, in logical pixels: the spec's declared
        /// numbers, with every `SizeMode::Content` axis replaced by what the resolved tree measured
        /// on the pass this was written. The spec cannot hold it, since a `Content` axis has no
        /// number until the tree is solved, and the positioner cannot wait for it, since
        /// `get_popup` consumes the whole positioner at creation.
        ///
        /// Zero on an axis means nothing has been measured yet, which is what a hidden popup's
        /// frozen 0x0 tree reports (ADR-0124). [`App::show_popup`] declines to open on that rather
        /// than substituting a stale number: the pass that reveals the popup is the pass that
        /// measures it, so the size is there by the time it is needed, and if it somehow is not,
        /// waiting one more pass is better than opening at the wrong size.
        requested: (f32, f32),
        /// What the *live* popup's positioner was given, or `None` while nothing is open. A pass
        /// whose [`Placement`] differs from this is one the open popup is the wrong size or in the
        /// wrong place for, and [`App::reposition_popup`] is what closes that gap: `get_popup`
        /// consumed the positioner at creation, so the only way to change any of it afterwards is
        /// `xdg_popup.reposition`.
        ///
        /// Without it a popup keeps whatever it opened at. That is invisible for a menu, whose
        /// contents are fixed, and wrong for anything measured: a battery tooltip opened on
        /// "69% charging" cannot grow when the estimate arrives and becomes
        /// "69% charging, 1h 20m to full", so the hover that was already up cuts the words off.
        positioned: Option<Placement>,
        /// ADR-0051 decision 2 latch: pointer count at compositor dismissal. It blocks replacement
        /// while unchanged, preventing a `popup_done`/`visible = true` click-outside livelock. A
        /// count, not a bool (first amendment), because the `visible = false` clear edge is not
        /// observable here.
        dismissed_at: Option<u64>,
        /// Last [`App::show_popup`] refusal logged for this visible run; throttle repeats
        /// (ADR-0049 amendment). Cleared on create or `visible = false`.
        refusal_logged: Option<PopupRefusal>,
    },
    Lock {
        /// Output covered by this lock instance; `lock` has no `output` property.
        output: wl_output::WlOutput,
        /// `None` until the lock is held (ADR-0052 decision 2). Dropping sends
        /// `ext_session_lock_surface_v1.destroy` and exposes a solid color; cleared on output
        /// removal or lock end.
        surface: Option<SessionLockSurface>,
    },
}
impl TrackedRole {
    /// This surface's `wl_surface`, or `None` for a hidden window/popup.
    pub(super) fn wl_surface(&self) -> Option<&wl_surface::WlSurface> {
        match self {
            TrackedRole::Panel { layer, .. } => layer.as_ref().map(LayerSurface::wl_surface),
            TrackedRole::Window { window, .. } => window.as_ref().map(WaylandSurface::wl_surface),
            TrackedRole::Popup { popup, .. } => popup.as_ref().map(WaylandSurface::wl_surface),
            TrackedRole::Lock { surface, .. } => surface.as_ref().map(SessionLockSurface::wl_surface),
        }
    }

    /// This surface as an `xdg_popup` parent, or `None` if hidden or unsupported
    /// (ADR-0051 decision 1).
    pub(super) fn as_popup_parent(&self) -> Option<PopupParent> {
        match self {
            TrackedRole::Panel { layer, .. } => layer.as_ref().map(|layer| PopupParent::Layer(layer.clone())),
            TrackedRole::Window { window, .. } => window.as_ref().map(|w| PopupParent::Xdg(w.xdg_surface().clone())),
            TrackedRole::Popup { popup, .. } => popup.as_ref().map(|p| PopupParent::Xdg(p.xdg_surface().clone())),
            // Lock surfaces are neither accepted parent type (`xdg_surface` or
            // `zwlr_layer_surface_v1`); while locked, only lock surfaces show (ADR-0042).
            TrackedRole::Lock { .. } => None,
        }
    }
}
/// Why [`App::show_popup`] declined a popup; used to throttle repeated refusal logs
/// (ADR-0049 amendment).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PopupRefusal {
    /// `grab = true` without a serial this turn (ADR-0051 decision 3).
    Unarmed,
    /// `grab = true` but no compositor seat exists.
    Seatless,
    /// `parent` names no shown surface, commonly a hidden parent window.
    HiddenParent,
    /// A `Content` axis with nothing measured on it yet, so there is no size to ask the positioner
    /// for. Ordinarily impossible, since the pass that makes a popup visible is the pass that
    /// measures it, so a standing one means the tree resolves to nothing on that axis.
    Unmeasured,
    /// The compositor bound `xdg_popup` below version 3, which is where `reposition` was added, so
    /// an open popup cannot be resized or moved and keeps what it opened at until it closes.
    Unrepositionable,
    /// The parent panel awaits its first configure, which asks for the pass that opens this one.
    UnconfiguredParent,
}
/// Everything an `xdg_positioner` is told, as one value: the size to ask for and the five fields
/// that place it. It exists so that what is sent and what is remembered cannot drift apart: a
/// popup repositions when this differs from what its live positioner was given, and a field added
/// here is compared by the same edit that starts sending it.
///
/// All `Copy`, so remembering one costs nothing. `PopupSpec`'s own `id` and `parent` are not here:
/// they are structural (ADR-0051 decision 1), and changing either is a different popup rather than
/// a repositioned one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Placement {
    pub(super) size: (f32, f32),
    pub(super) anchor_rect: crate::geometry::LogicalRect,
    pub(super) anchor: node::PopupAnchor,
    pub(super) gravity: node::PopupAnchor,
    pub(super) constraint_adjustment: node::ConstraintAdjustment,
    pub(super) offset: node::PopupOffset,
}

impl Placement {
    /// What `spec` asks for at `size`, the pair `apply_resolved_state` measured for it (see
    /// [`popup_requested_size`]).
    pub(super) fn of(spec: &PopupSpec, size: (f32, f32)) -> Self {
        Self {
            size,
            anchor_rect: spec.anchor_rect,
            anchor: spec.anchor,
            gravity: spec.gravity,
            constraint_adjustment: spec.constraint_adjustment,
            offset: spec.offset,
        }
    }

    /// The anchor rect measured from a parent window's geometry origin, which xdg-shell uses, rather than its buffer's.
    pub(super) fn within_geometry_of(self, (x, y): (f32, f32)) -> Self {
        Self {
            anchor_rect: crate::geometry::LogicalRect {
                x: self.anchor_rect.x - x,
                y: self.anchor_rect.y - y,
                ..self.anchor_rect
            },
            ..self
        }
    }

    /// Whether both axes have a size to ask for. A `Content` axis reads zero until the tree is
    /// measured, and `set_size` raises `invalid_input` on a zero.
    pub(super) fn is_measured(&self) -> bool {
        self.size.0 > 0.0 && self.size.1 > 0.0
    }
}

/// What the next `xdg_positioner::set_size` should ask for: the spec's own numbers, with each
/// `Content` axis taken from the box the layout pass measured for this surface's root.
///
/// `ceil`, not `round`: a card measuring 252.48 needs 253 or the half pixel it asked for is the
/// half pixel the surface cuts off, which is the whole failure this sizing exists to end. Rounding
/// is right for an anchor rect, which names a point, and wrong for an extent, which names room.
///
/// A `Content` axis the tree reports as zero stays zero, for [`App::show_popup`] to decline on.
pub(super) fn popup_requested_size(spec: &PopupSpec, root: crate::geometry::LogicalRect) -> (f32, f32) {
    let axis = |mode: node::SizeMode, measured: f32| match mode {
        node::SizeMode::Pixels(px) => px,
        _ => measured.max(0.0).ceil(),
    };
    (axis(spec.width, root.width), axis(spec.height, root.height))
}

/// Popup roots: `Popup::from_surface` roots windows/nested popups at creation; a panel has no
/// `xdg_surface`, so layer-shell's `get_popup` must root the raw popup before its initial commit.
pub(super) enum PopupParent {
    Layer(LayerSurface),
    Xdg(xdg_surface::XdgSurface),
}
pub(super) struct TrackedSurface {
    /// Declared before `role`, which owns the `wl_surface`. Rust drops fields top to bottom and
    /// wayland-egl requires `wl_egl_window_destroy` first. Every explicit teardown path sequences
    /// this by hand; an implicit drop, reachable when a fatal EGL error unwinds `App`, does not.
    pub(super) bound: Option<BoundSurface>,
    /// Fractional-scale and viewport objects must be destroyed before their `wl_surface`.
    pub(super) scale: super::scale::SurfaceScale,
    pub(super) role: TrackedRole,
    /// `surface_id`: `"{id}@{output}"` for panels, bare `id` for windows; shared
    /// by Lua, the retained scene and Wayland.
    pub(super) surface_id: String,
    pub(super) map_state: MapState,
    /// Latest configure size, for the EGL bind (see [`App::bind_and_clear`]).
    pub(super) configured_size: (u32, u32),
    /// Last display list and size. The size matters because a resized EGL surface has empty
    /// buffers; clear on rebind or any branch that cannot prove the pixels still match, or a stale
    /// frame can remain with no redraw trigger.
    pub(super) last_painted: Option<(PaintKey, layout::paint::DisplayList)>,
    /// Damage of the frames presented before, newest first, `None` for the whole surface: what a
    /// reused back buffer lacks (ADR-0258).
    pub(super) damage_history: Vec<Option<Vec<PhysicalRect>>>,
    pub(super) dirty: bool,
    /// When the pixels on screen go stale although `last_painted` still describes them, so a paint
    /// must run even against an identical list (ADR-0182). Set when a decode lands for a file this
    /// surface draws, and to an animated source's next-frame instant (ADR-0233): the list is
    /// unchanged, the texture behind it is not.
    ///
    /// Kept apart from clearing `last_painted` because that list is also the pin set
    /// `ImageCache::trim` reads. Dropping it unpinned every image a mapped surface was showing for
    /// the width of one repaint, and a wallpaper mid-dissolve repaints every frame, so `trim`
    /// kept landing in that window, evicting a whole picker's thumbnails, which then re-decoded,
    /// landed, and unpinned everything again.
    pub(super) stale: Option<std::time::Instant>,
    /// Files whose decode landed since this surface last painted, which the paint damages the
    /// shader draws sampling them for (ADR-0430).
    pub(super) landed: Vec<std::path::PathBuf>,
    /// A frame callback requested and not answered yet. A repaint waits for it rather than drawing
    /// a second frame into the same refresh, which the compositor would never show.
    pub(super) frame_pending: bool,
    /// The pending callback advances tweens. Off when only a `mask_slots` fade or a live `capture` asked for it: a tick can
    /// reach Lua (a table's `__index`, the VM's heap), so one per keystroke frame would tell it when
    /// a key was pressed.
    pub(super) frame_ticks: bool,
    /// When a tree that only holds (a `delay`, a keyframe segment that ends where it began) moves
    /// again; it asks for no frame callback until then.
    pub(super) hold_until: Option<std::time::Instant>,
    /// When this wallpaper counts as still ([`App::release_still_backgrounds`]).
    pub(super) still_due: Option<std::time::Instant>,
    /// A repaint passed over for `frame_pending`, owed once the callback lands even if no tween
    /// ticks then.
    pub(super) paint_deferred: bool,
    /// This surface's `ext_background_effect_surface_v1` (ADR-0195). `None` on a compositor without
    /// the protocol, and on every surface whose tree never sets `compositor_blur`. [`App::drop_role_object`]
    /// destroys it with its `wl_surface`: `set_blur_region` on an inert one kills the client.
    pub(super) blur_effect: Option<ExtBackgroundEffectSurfaceV1>,
    /// The blur region last sent, so an unchanged one is not resent.
    pub(super) last_blur_region: Vec<crate::geometry::PhysicalRect>,
    /// The input region last sent, `None` before this `wl_surface` was sent one (ADR-0261).
    pub(super) last_input_region: Option<Vec<crate::geometry::PhysicalRect>>,
    /// This surface's keyboard-shortcuts inhibitor, only while it asks (`App::sync_shortcuts_inhibitor`).
    pub(super) shortcuts_inhibitor: Option<ZwpKeyboardShortcutsInhibitorV1>,
    /// Hover signals currently hovered or awaiting a pointer-leave crossing on this surface, paired
    /// with the declaring node's latest `on_hover` so removed/replaced nodes still clear.
    pub(super) last_hover: Vec<(crate::lua::signal::Signal, Option<Function>)>,
}
impl TrackedSurface {
    pub(super) fn new(role: TrackedRole, surface_id: String) -> Self {
        Self {
            bound: None,
            scale: super::scale::SurfaceScale::integer(),
            role,
            surface_id,
            map_state: MapState::Unmapped,
            configured_size: (0, 0),
            last_painted: None,
            damage_history: Vec::new(),
            dirty: true,
            stale: None,
            landed: Vec::new(),
            frame_pending: false,
            frame_ticks: true,
            hold_until: None,
            still_due: None,
            paint_deferred: false,
            blur_effect: None,
            last_blur_region: Vec::new(),
            last_input_region: None,
            shortcuts_inhibitor: None,
            last_hover: Vec::new(),
        }
    }

    /// A panel on the `background` layer: the wallpaper.
    fn is_background(&self) -> bool {
        matches!(&self.role, TrackedRole::Panel { spec, .. } if spec.topology.layer == node::LayerKind::Background)
    }

    /// Whether the repaint this surface owes has come due; see [`TrackedSurface::stale`].
    fn owes_a_paint(&self) -> bool {
        self.stale.is_some_and(|due| due <= std::time::Instant::now())
    }

    /// Owes a repaint no tree change will ask for: a texture behind an unchanged list, or one
    /// deferred to a frame callback that has since landed.
    fn due_a_repaint(&self) -> bool {
        self.owes_a_paint() || (self.paint_deferred && !self.frame_pending)
    }

    /// Asks for the next frame callback, carried by the caller's commit; see
    /// [`TrackedSurface::frame_pending`] and [`TrackedSurface::frame_ticks`].
    fn request_frame(&mut self, qh: &QueueHandle<App>, ticks: bool) -> Option<&wl_surface::WlSurface> {
        let surface = self.role.wl_surface()?;
        surface.frame(qh, FrameCallbackData(surface.clone()));
        (self.frame_pending, self.frame_ticks) = (true, ticks);
        Some(surface)
    }

    /// Owes a rebuild and a paint, even against an identical list; see [`TrackedSurface::stale`].
    pub(super) fn mark_stale(&mut self) {
        self.dirty = true;
        self.stale = Some(std::time::Instant::now());
    }

    /// [`TrackedSurface::mark_stale`] for `files` landing, kept for the paint's damage.
    pub(super) fn mark_landed(&mut self, files: &[std::path::PathBuf]) {
        self.mark_stale();
        self.note_landed(files);
    }

    /// Keeps `files` for the next paint's damage, once each: landed, or refused and owed a retry.
    pub(super) fn note_landed(&mut self, files: &[std::path::PathBuf]) {
        for file in files {
            if !self.landed.contains(file) {
                self.landed.push(file.clone());
            }
        }
    }

    /// What `list` repaints against the list last painted at `paint_key`, inside `surface_rect`;
    /// `None` for all of it. Takes the files noted since the last paint.
    pub(super) fn damage(
        &mut self,
        list: &layout::paint::DisplayList,
        paint_key: PaintKey,
        owed: bool,
        surface_rect: crate::geometry::PhysicalRect,
    ) -> Option<Vec<crate::geometry::PhysicalRect>> {
        let landed = std::mem::take(&mut self.landed);
        let (_, painted) = self.last_painted.as_ref().filter(|(size, _)| *size == paint_key)?;
        Some(list.damage_since(painted, owed, &landed).into_iter().map(|rect| rect.intersect(surface_rect)).collect())
    }

    /// [`App::drop_role_object`]'s per-entry half.
    fn forget_role_object(&mut self) {
        if let Some(inhibitor) = self.shortcuts_inhibitor.take() {
            inhibitor.destroy();
        }
        self.scale.destroy();
        match &mut self.role {
            TrackedRole::Panel { layer, .. } => drop(layer.take()),
            TrackedRole::Window { window, refusal_logged, .. } => {
                drop(window.take());
                *refusal_logged = false;
            }
            TrackedRole::Popup { popup, parent_id, positioned, .. } => {
                drop(popup.take());
                *parent_id = None;
                *positioned = None;
            }
            TrackedRole::Lock { surface, .. } => drop(surface.take()),
        }
        // After the surface, not before: a live surface losing its effect falls back to a blanket
        // compositor blur rule for its closing snapshot (see `release_blur_effect`).
        if let Some(effect) = self.blur_effect.take() {
            effect.destroy();
        }
        self.last_blur_region.clear();
        self.last_input_region = None;
        // A destroyed surface's callback never comes.
        self.frame_pending = false;
        self.map_state = MapState::Unmapped;
        // Those pixels are gone, and a kept list would pin its images through `trim` (ADR-0182).
        self.last_painted = None;
        self.configured_size = (0, 0);
        self.dirty = true;
    }
}

/// Initial `visible`, with a role-aware fallback when startup apply has no tree
/// (`Scene::apply` rolled back): panels default visible to keep the shell up, painting nothing
/// until the next re-resolve; windows/popups default hidden (ADR-0049 decision 1), and locks have
/// no `visible` property (ADR-0042).
fn starting_visible(resolved: Option<bool>, roster: &SurfaceSpec) -> bool {
    resolved.unwrap_or(match roster {
        SurfaceSpec::Panel(_) => true,
        SurfaceSpec::Window(_) | SurfaceSpec::Popup(_) | SurfaceSpec::Lock(_) => false,
    })
}
impl App {
    pub(super) fn surface_scale(
        &self,
        surface: &wl_surface::WlSurface,
        qh: &QueueHandle<App>,
    ) -> super::scale::SurfaceScale {
        self.scale_globals
            .as_ref()
            .map_or_else(super::scale::SurfaceScale::integer, |globals| globals.surface(surface, qh))
    }

    /// Owes each of `instance_ids` a repaint for a tree changed outside a pass or tick: a wheel
    /// scrolled it in place.
    pub(in crate::wayland) fn mark_surfaces_stale(&mut self, instance_ids: &[String]) {
        for surface in self.surfaces.iter_mut().filter(|surface| instance_ids.contains(&surface.surface_id)) {
            surface.stale = Some(std::time::Instant::now());
        }
    }

    /// Track each evaluated instance (ADR-0038 decision 1, ADR-0049 decision 1). Panels create
    /// their layer object regardless of `visible`; windows/popups create only when visible, through
    /// the same show paths used later. `specs` supplies roster/role, while resolved properties
    /// supply fields; signal-bound roster placeholders are unsafe for popup positioners, so later
    /// passes re-derive them. Neither declarations nor roles change on a re-resolve (ADR-0049
    /// decision 3). Missing declarations log and skip. Startup passes all instances;
    /// hotplug passes only additions.
    pub(super) fn create_surfaces(
        &mut self,
        qh: &QueueHandle<App>,
        specs: &[SurfaceSpec],
        instances: &[SurfaceInstance],
    ) {
        // Re-read outputs because this also runs after hotplug.
        let outputs: HashMap<String, wl_output::WlOutput> = self
            .output_state
            .outputs()
            .enumerate()
            .filter_map(|(index, output)| {
                let info = self.output_state.info(&output)?;
                Some((super::output::output_name(index, info.name.as_deref()), output))
            })
            .collect();

        for instance in instances {
            let Some(roster) = specs.iter().find(|spec| spec.declared_id() == instance.declared_id) else {
                debug!(2; "instance {:?} has no matching declaration; skipping", instance.instance_id);
                continue;
            };
            let tree = self.client.scene().surface(&instance.instance_id);
            let visible = starting_visible(tree.map(|tree| tree.visible), roster);
            // Use resolved properties, not the raw roster. For popups this is permanent: each
            // `PopupSpec` field is consumed by `get_popup`, and no `xdg_popup.reposition` exists,
            // so a raw signal placeholder (`DEFERRED_POPUP_EXTENT`, 1x1 at 0,0) lasts its life.
            let spec = match tree.map(|tree| roster.resolved(&tree.properties)) {
                Some(Ok(fresh)) => fresh,
                Some(Err(err)) => {
                    log_invalid_re_resolve(&instance.instance_id, roster.role(), err);
                    roster.clone()
                }
                None => roster.clone(),
            };

            // The solved root box, for a panel measuring an axis from its content. Zero without a
            // tree, and zero while hidden (an invisible root resolves to no geometry at all),
            // which `create_panel` reads as "not measured yet".
            let measured = tree.map_or(layout::LogicalSize::default(), |tree| layout::LogicalSize {
                width: tree.rect.width,
                height: tree.rect.height,
            });

            match &spec {
                SurfaceSpec::Panel(panel) => self.create_panel(qh, panel, instance, &outputs, visible, measured),
                SurfaceSpec::Window(window) => self.create_window(qh, window, instance, visible),
                SurfaceSpec::Popup(popup) => self.create_popup(qh, popup, instance, visible),
                SurfaceSpec::Lock(_) => self.create_lock(instance, &outputs),
            }
        }
        // On monitor hotplug, give the newly advertised output its lock surface (ADR-0042), or
        // the compositor paints a solid color there. No-op without a held lock.
        self.ensure_lock_surfaces(qh);
    }

    /// Destroys one surface instance (ADR-0038 decision 3). An unplugged monitor produces both
    /// `zwlr_layer_surface_v1::closed` and `OutputHandler::output_destroyed`, in either order; the
    /// no-op handles whichever callback arrives second.
    pub(super) fn destroy_surface_by_id(&mut self, instance_id: &str) {
        self.untrack_surface(instance_id);
        // `App::surfaces` and `Scene::surfaces` are different maps. Also for an instance never
        // tracked, such as a panel refused at creation, which still has a tree.
        self.client.forget_surface(instance_id);
    }

    /// Destroys the surfaces a reload removed, after the turn's swaps (#116).
    pub(in crate::wayland) fn finish_reload(&mut self) {
        let removals = self.reload_removals.take().unwrap_or_default();
        for instance_id in &removals {
            self.destroy_surface_by_id(instance_id);
        }
        // This turn's pass and accessibility sync ran while they were alive; the next turn catches up.
        if !removals.is_empty() {
            self.waker.wake();
        }
    }

    /// Once per turn, after this turn's shows and hides: a surface with a role object is shown, so
    /// one that lost it since the last call resets its `reset_on_close` list (ADR-0289).
    pub(in crate::wayland) fn reset_closed_surfaces(&mut self) {
        let shown: Vec<&str> = (self.surfaces.iter())
            .filter(|surface| surface.map_state != MapState::Unmapped)
            .map(|surface| surface.surface_id.as_str())
            .collect();
        self.client.reset_closed_surfaces(&shown);
    }

    /// Drops one tracked surface's role object and entry, keeping its retained tree for a same-id
    /// rebuild (ADR-0216).
    pub(super) fn untrack_surface(&mut self, instance_id: &str) {
        let Some(index) = self.surfaces.iter().position(|s| s.surface_id == instance_id) else {
            return;
        };
        // Before `remove` invalidates indices; the scrubs read the tree.
        self.drop_role_object(index);
        self.surfaces.remove(index);
    }

    /// A configure records the compositor size, updates scene geometry and exclusive zone, and
    /// presents (a single-pixel buffer for a static solid background panel, or EGL). Layer-shell
    /// panels, popups and lock surfaces use this path from their configure handlers.
    pub(super) fn bind_and_clear(&mut self, index: usize, width: u32, height: u32) {
        self.set_surface_size(index, (width, height));
        // No buffer may attach before this first or remap configure; everything below may draw.
        self.map_on_configure(index);
        // Only `Reserve` depends on the configured size; the rest went out before the first commit.
        if matches!(&self.surfaces[index].role, TrackedRole::Panel { spec, .. } if spec.exclusive == node::Exclusive::Reserve)
        {
            self.apply_exclusive_zone(index);
        }
        // Apply resolved state on first configure too: a full transparent panel can otherwise mark
        // the scene clean before its input region is ever set and swallow clicks behind it.
        self.apply_resolved_state(index);

        // A remap commit may be awaiting configure, so reject every state except `Mapped`.
        if self.surfaces[index].map_state != MapState::Mapped {
            return;
        }

        self.paint_surface(index);
        self.trim_images();
        self.sync_captures();
    }

    /// A popup that waits on a panel ([`PopupRefusal::UnconfiguredParent`], or `HiddenParent` when
    /// it was visited before the panel's show) owes a whole pass: the size change narrows it to the
    /// panel. A popup whose parent stays hidden costs one whole pass per surface mapped meanwhile.
    pub(super) fn map_on_configure(&mut self, index: usize) {
        if self.surfaces[index].map_state != MapState::AwaitingConfigure {
            return;
        }
        self.surfaces[index].map_state = MapState::Mapped;
        let waiting = |s: &TrackedSurface| {
            matches!(
                s.role,
                TrackedRole::Popup {
                    refusal_logged: Some(PopupRefusal::UnconfiguredParent | PopupRefusal::HiddenParent),
                    ..
                }
            )
        };
        if self.surfaces.iter().any(waiting) {
            self.client.mark_dirty();
        }
    }

    /// Records the logical buffer size; the next paint resizes the EGL window to it.
    pub(super) fn set_surface_size(&mut self, index: usize, (width, height): (u32, u32)) {
        self.surfaces[index].configured_size = (width, height);
        // The next resolve uses the granted size and coalesces configures received in one turn.
        self.client.set_instance_size(
            &self.surfaces[index].surface_id,
            layout::LogicalSize { width: width as f32, height: height as f32 },
        );
    }

    /// The only teardown; its order is ADR-0213's.
    pub(super) fn drop_role_object(&mut self, index: usize) {
        self.release_blur_effect(index);
        // xdg-shell rejects a parent destroyed under live popups.
        self.drop_child_popups(index);
        self.release_bound(index);
        self.surfaces[index].forget_role_object();
        // No paint may follow to cancel the decodes only this surface asked for.
        self.image_cache.begin_paint();
        self.trim_images();
        // Nor to end the captures only it showed.
        self.sync_captures();
        if matches!(self.surfaces[index].role, TrackedRole::Window { .. }) {
            crate::lua::toplevel::publish(self.client.lua(), &self.surfaces[index].surface_id, Default::default());
        }
        // No `leave` follows a client-side destroy; stale focus would scrub and re-arm every frame.
        if self.focus.keyboard.as_deref() == Some(self.surfaces[index].surface_id.as_str()) {
            self.focus.keyboard = None;
            self.keyboard_lost();
            self.set_control_focus(None);
            self.focus_secure_submit(None);
        }
        if self.focus.control.as_ref().is_some_and(|focus| focus.surface_id == self.surfaces[index].surface_id) {
            self.set_control_focus(None);
        }
        self.focus.awaiting_keyboard.take_if(|armed| *armed == self.surfaces[index].surface_id);
        if self.finger_index() == Some(index) {
            self.finger_cancel();
        }
        // More than tint: `on_hover(false)` is how a config releases what hovering took.
        self.pointer_left_destroyed_surface(index);
        self.drag_surface_destroyed(&self.surfaces[index].surface_id.clone());
        debug!("{} destroyed", self.surfaces[index].surface_id);
    }

    /// Resolve a raw `wl_surface` from pointer or keyboard events. `None` is routine:
    /// per-seat/per-commit objects can name a surface destroyed by output change or `visible`
    /// flip (ADR-0049 decision 1).
    pub(super) fn index_of_surface(&self, surface: &wl_surface::WlSurface) -> Option<usize> {
        self.surfaces.iter().position(|s| s.role.wl_surface() == Some(surface))
    }

    /// [`App::index_of_surface`] as a surface id.
    pub(super) fn surface_id_for(&self, surface: &wl_surface::WlSurface) -> Option<&str> {
        self.index_of_surface(surface).map(|index| self.surfaces[index].surface_id.as_str())
    }
}

#[cfg(test)]
impl App {
    /// Records surface `index`'s list as painted: these tests have no GL to paint it with.
    pub(super) fn painted_for_test(&mut self, index: usize) {
        let tree = self.client.scene().surface(&self.surfaces[index].surface_id);
        let list = layout::paint::build_with_control(tree.unwrap(), 1.0, &[], None, &self.shaping);
        let key = PaintKey { physical: (100, 32), scale_120: 120, logical: (100, 32), fonts: 0 };
        self.surfaces[index].last_painted = Some((key, list));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_omitted_popup_axis_takes_the_measured_box_a_declared_one_ignores_it_and_nothing_measured_stays_zero() {
        // The whole point of the `Content` axis: the number the positioner is given comes from
        // what the tree measured, not from a guess in the config. A declared axis is untouched by
        // the measurement, so one axis can be fixed and the other fitted.
        let measured = LogicalRect { x: 0.0, y: 0.0, width: 252.48, height: 36.0 };
        let mut spec = popup_spec_fixture();
        assert_eq!(popup_requested_size(&spec, measured), (200.0, 120.0), "declared numbers win outright");

        spec.width = node::SizeMode::Content;
        assert_eq!(
            popup_requested_size(&spec, measured),
            (253.0, 120.0),
            "252.48 rounds *up*: 252 would cut the half pixel the card asked for, which is the clipping this ends"
        );

        spec.height = node::SizeMode::Content;
        assert_eq!(popup_requested_size(&spec, measured), (253.0, 36.0));

        // A content axis measuring nothing stays zero for `show_popup` to decline on. A hidden
        // popup's tree is frozen at 0x0 (ADR-0124). Reporting that honestly is what lets
        // `show_popup` wait a pass instead of opening at a size nothing measured.
        let nothing = LogicalRect::default();
        assert_eq!(popup_requested_size(&spec, nothing), (0.0, 0.0));
    }

    fn popup_spec_fixture() -> PopupSpec {
        PopupSpec {
            id: "menu".to_string(),
            parent: "bar".to_string(),
            anchor_rect: LogicalRect { x: 997.0, y: 4.0, width: 86.0, height: 24.0 },
            width: SizeMode::Pixels(200.0),
            height: SizeMode::Pixels(120.0),
            anchor: PopupAnchor::BottomLeft,
            gravity: PopupAnchor::BottomRight,
            constraint_adjustment: ConstraintAdjustment::default(),
            offset: node::PopupOffset { x: 0.0, y: 4.0 },
            grab: true,
        }
    }

    fn window(id: &str) -> WindowSpec {
        WindowSpec {
            id: id.to_string(),
            title: String::new(),
            app_id: format!("mantle-{id}"),
            min_size: None,
            max_size: None,
            decorations: Default::default(),
            geometry_inset: Default::default(),
        }
    }

    #[test]
    fn a_dropped_role_object_leaves_an_unmapped_entry_that_pins_nothing() {
        let mut tracked = TrackedSurface::new(
            TrackedRole::Window { window: None, spec: window("settings"), geometry: (0, 0), refusal_logged: true },
            "settings".to_string(),
        );
        tracked.map_state = MapState::Mapped;
        tracked.last_painted = Some((
            PaintKey { physical: (640, 480), scale_120: 120, logical: (640, 480), fonts: 0 },
            layout::paint::DisplayList::default(),
        ));
        tracked.last_blur_region.push(crate::geometry::PhysicalRect { x0: 0, y0: 0, x1: 4, y1: 4 });
        tracked.last_input_region = Some(Vec::new());

        tracked.forget_role_object();

        assert_eq!(tracked.map_state, MapState::Unmapped);
        assert!(
            matches!(tracked.role, TrackedRole::Window { refusal_logged: false, .. }),
            "dropping the role object clears any logged refusal"
        );
        assert!(tracked.last_painted.is_none(), "a kept list pins its images in `ImageCache::trim`");
        assert!(tracked.last_blur_region.is_empty());
        assert!(tracked.last_input_region.is_none());
    }

    /// ADR-0430. No paint follows a teardown, so it cancels the decodes only that surface asked for.
    #[test]
    fn a_dropped_role_object_cancels_the_decodes_it_alone_asked_for() {
        let (mut app, _dir, _queue, _mock) = App::test_app_with_wire(
            r#"return panel { id = "bar", layer = "top", width = 10, height = 10, child = rect {} }"#,
        );
        let wall = std::path::Path::new("/wall.png");
        app.image_cache.pend_sampler_for_test(wall);
        app.drop_role_object(0);
        assert!(!app.image_cache.has_sampler_slot_for_test(wall));
    }

    /// ADR-0430. A landing is noted only on the surfaces whose last list draws the file.
    #[test]
    fn a_landing_is_noted_on_the_surfaces_drawing_it() {
        let (mut app, _dir, _queue, _mock) = App::test_app_with_wire(
            r#"return panel { id = "bar", layer = "top", width = 10, height = 10, child = rect {} }"#,
        );
        let list = shader_list();
        let key = PaintKey { physical: (8, 8), scale_120: 120, logical: (8, 8), fonts: 0 };
        app.surfaces[0].last_painted = Some((key, list));
        let [wall, other] = ["/wall.png", "/other.png"].map(std::path::PathBuf::from);
        app.mark_surfaces_landed(std::slice::from_ref(&other));
        assert!(app.surfaces[0].landed.is_empty());
        app.mark_surfaces_landed(std::slice::from_ref(&wall));
        assert_eq!(app.surfaces[0].landed, [wall]);
    }

    /// ADR-0430. A landing owes a paint and is kept, once per file, for that paint's damage, which
    /// covers the shader sampling it and takes it.
    #[test]
    fn a_landing_is_kept_for_the_next_paints_damage() {
        let mut tracked = TrackedSurface::new(
            TrackedRole::Window { window: None, spec: window("settings"), geometry: (0, 0), refusal_logged: false },
            "settings".to_string(),
        );
        let [a, b] = ["/a.png", "/wall.png"].map(std::path::PathBuf::from);
        tracked.mark_landed(std::slice::from_ref(&a));
        tracked.mark_landed(&[a.clone(), b.clone()]);
        assert!(tracked.stale.is_some());
        assert_eq!(tracked.landed, [a, b]);
        let (list, key) = (shader_list(), PaintKey { physical: (8, 8), scale_120: 120, logical: (8, 8), fonts: 0 });
        let whole = crate::geometry::PhysicalRect { x0: 0, y0: 0, x1: 8, y1: 8 };
        assert_eq!(tracked.damage(&list, key, false, whole), None, "nothing painted: all of it");
        tracked.last_painted = Some((key, list.clone()));
        tracked.note_landed(&[std::path::PathBuf::from("/wall.png")]);
        assert_eq!(tracked.damage(&list, key, false, whole), Some(vec![whole]));
        assert_eq!(tracked.damage(&list, key, false, whole), Some(vec![]), "taken");
    }

    /// A list of one 8 px `shader` node sampling `/wall.png`.
    fn shader_list() -> layout::paint::DisplayList {
        use crate::layout::paint::{Draw, DrawCmd, ShaderRole};
        let owner = (crate::layout::scene::NodeId::test(1), ShaderRole::Node);
        let draw = Draw::Shader {
            source: "/fx.frag".into(),
            version: Default::default(),
            progress: 0.0,
            params: Vec::new(),
            images: vec![("tex".into(), "/wall.png".into(), Default::default(), owner)],
            alpha: 1.0,
            scale: 1.0,
        };
        let rect = crate::geometry::LogicalRect { x: 0.0, y: 0.0, width: 8.0, height: 8.0 };
        let clip = crate::geometry::PhysicalRect { x0: 0, y0: 0, x1: 8, y1: 8 };
        layout::paint::DisplayList { commands: vec![DrawCmd { rect, clip, draw }] }
    }

    /// A push while a frame callback is pending defers its repaint to that callback, which then
    /// owes it even when no tween ticks: the last tween frame may already have been drawn.
    #[test]
    fn a_repaint_deferred_to_a_frame_callback_comes_due_when_it_lands() {
        let mut tracked = TrackedSurface::new(
            TrackedRole::Window { window: None, spec: window("settings"), geometry: (0, 0), refusal_logged: false },
            "settings".to_string(),
        );
        assert!(!tracked.due_a_repaint(), "nothing deferred, nothing stale");
        (tracked.frame_pending, tracked.paint_deferred) = (true, true);
        assert!(!tracked.due_a_repaint(), "a second frame in one refresh is never shown");
        tracked.frame_pending = false;
        assert!(tracked.due_a_repaint());
        assert!(turn::narrowed_repaint_covers(&[], "settings", tracked.due_a_repaint()));

        (tracked.frame_pending, tracked.paint_deferred) = (true, true);
        tracked.forget_role_object();
        assert!(tracked.due_a_repaint(), "a destroyed surface's callback never lands, so none is awaited");
    }
}
