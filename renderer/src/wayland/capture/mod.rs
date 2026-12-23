//! `capture` node protocol client (ADR-0248): ext-image-copy-capture-v1 first, wlr-screencopy
//! fallback or for a `region`. Hand-dispatched beside SCTK, like ADR-0009's text-input-v3. dma-buf negotiation
//! (ADR-0248 amendment) lives in `gpu`, using `wayland::dmabuf`; `picture` reads landed frames for a paint.
//!
//! Only the decision functions and teardown are unit tested; the rest is thin
//! protocol translation a mock isn't worth writing.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use femtovg::ImageId;
use khronos_egl as khr;
use wayland_client::globals::GlobalList;
use wayland_client::protocol::{wl_callback, wl_output, wl_shm};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, delegate_noop};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1, ext_output_image_capture_source_manager_v1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1, ext_image_copy_capture_manager_v1, ext_image_copy_capture_session_v1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1;
use wayland_protocols_wlr::screencopy::v1::client::{zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1};

use shared::warn;

use crate::geometry::LogicalRect;
use crate::image::capture::{CaptureCache, DamageRect, crop_fraction};
use crate::layout::node::CaptureTarget;
use crate::layout::paint::CaptureNode;
use crate::layout::scene::NodeId;

use super::App;
use super::dmabuf::{DmabufShape, DmabufSwapchain, FormatModifier};
use super::egl::{EglState, Fence};

mod desktop;
mod ext;
mod gpu;
mod picture;
mod shm;
mod windows;
mod wlr;

use gpu::{DmabufOffer, DmabufProbe};
pub(super) use picture::read_landed;
use shm::NegotiatedBuffer;

/// The capture protocols this compositor offers, bound once at startup (ADR-0248 decision 1).
struct Backend {
    ext: Option<ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1>,
    outputs: Option<ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1>,
    windows: Option<windows::Windows>,
    wlr: Option<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1>,
}

/// Which protocol one source captures through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Protocol {
    Ext,
    Wlr,
}

/// ext first (ADR-0248 decision 1), but a `region` prefers wlr, which crops at the source
/// (ADR-0263).
fn pick_protocol(region: bool, ext: bool, wlr: bool) -> Option<Protocol> {
    match (ext, wlr) {
        (_, true) if region || !ext => Some(Protocol::Wlr),
        (true, _) => Some(Protocol::Ext),
        _ => None,
    }
}

/// When a live source may next request: `1 / fps` after its previous request, so the
/// compositor's latency overlaps the wait instead of adding to it (ADR-0263). `None` is due now.
fn next_request_at(last_request: Option<Instant>, fps: f32) -> Option<Instant> {
    last_request.map(|last| last + Duration::from_secs_f32(1.0 / fps))
}

/// How long a request may keep the buffer a picture must be read from again before it is taken back.
const RESIZE_AFTER: Duration = Duration::from_millis(50);

/// The grid slot a request made at `now` takes: its due time, so a late wake does not stretch the
/// period, or `now` once over a period late, so a stall does not burst.
fn request_slot(last_request: Option<Instant>, fps: f32, now: Instant) -> Instant {
    let period = Duration::from_secs_f32(1.0 / fps);
    next_request_at(last_request, fps).filter(|due| now.saturating_duration_since(*due) < period).unwrap_or(now)
}

/// One `Done` batch, held while a frame is outstanding (ADR-0248 amendment decision 6).
struct DoneOffer {
    width: u32,
    height: u32,
    shm_format: Option<wl_shm::Format>,
    dmabuf_formats: Vec<FormatModifier>,
}

/// Ext protocol state for one source: the session persists across frames; `negotiating` and
/// `damage` are per-frame, set by events and consumed by `Done`/`Ready`.
#[derive(Default)]
struct ExtProto {
    session: Option<ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1>,
    /// The `paint_cursor` this session was created with; a change needs a fresh session.
    paint_cursor: bool,
    /// Awaiting `Ready`/`Failed`; a second `create_frame` meanwhile is `duplicate_frame`.
    frame: Option<ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1>,
    negotiating: Option<(u32, u32, Option<wl_shm::Format>)>,
    /// The last `Done`'s shm offer, kept while dma-buf runs so a dma-buf failure can fall back
    /// without a new `Done` (amendment decision 4).
    shm_negotiated: Option<(u32, u32, wl_shm::Format)>,
    buffer: Option<NegotiatedBuffer>,
    /// A `Done` that arrived while `frame` was outstanding or unread, applied by the next request
    /// (amendment decision 6).
    pending_done: Option<DoneOffer>,
    damage: Vec<DamageRect>,
    dmabuf_formats: Vec<FormatModifier>,
    /// This frame's `transform` event; `Ready` hands it to the cache, `Normal` when none came.
    transform: Option<wl_output::Transform>,
}

/// wlr has no persistent session object; `buffer` is this source's own cross-frame state instead.
#[derive(Default)]
struct WlrProto {
    /// Awaiting `Ready`/`Failed`, destroyed with the source.
    frame: Option<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1>,
    negotiating: Option<(u32, u32, u32, wl_shm::Format)>,
    buffer: Option<NegotiatedBuffer>,
    damage: Vec<DamageRect>,
    /// wlr-screencopy names one fourcc per frame, no modifier list (`(width, height, fourcc)`);
    /// consumed at `BufferDone`.
    dmabuf_format: Option<(u32, u32, u32)>,
    /// Whether this frame copies into the dma-buf slot. `dmabuf_state` is not enough: a frame
    /// with no `linux_dmabuf` offer copies through shm while the shape stays set.
    dmabuf_active: bool,
    /// The frame's `flags` event said its rows run bottom-up; `Ready` flips them upright.
    y_invert: bool,
}

enum Proto {
    Ext(ExtProto),
    Wlr(WlrProto),
}

/// One source's dma-buf negotiation outcome; `Failed` is terminal.
#[derive(Clone, Copy)]
enum DmabufState {
    Untried,
    Shaped(DmabufShape),
    Failed,
}

impl DmabufState {
    fn shape(self) -> Option<DmabufShape> {
        match self {
            Self::Shaped(shape) => Some(shape),
            _ => None,
        }
    }
}

struct CaptureSource {
    target: CaptureTarget,
    /// Frames per second, `None` one-shot (ADR-0263).
    live: Option<f32>,
    paint_cursor: bool,
    region: Option<LogicalRect>,
    protocol: Protocol,
    /// A frame requested and not yet `Ready`/`Failed`: `sync_captures` requests another only once
    /// this clears (ADR-0248 decision 3).
    in_flight: bool,
    last_request: Option<Instant>,
    /// Wants a frame its cap does not yet allow; `CaptureRegistry::next_request_deadline` wakes for it.
    deferred: bool,
    /// Whether a frame has landed for the current target; a one-shot source reads this to want
    /// no more once it has one.
    captured: bool,
    proto: Option<Proto>,
    /// Stops a persistent failure from retrying every turn. Outputs retry on topology changes;
    /// windows need a new target or node, so a reused address cannot revive a closed source.
    failed: bool,
    warned_missing_output: bool,
    /// This source's dma-buf double buffer (ADR-0248 amendment decision 3). Unused unless
    /// `dmabuf_state` is `Shaped`.
    dmabuf: DmabufSwapchain,
    /// Where this source's dma-buf negotiation stands; `Untried` and `Failed` both draw through shm.
    /// `Failed` is permanent (amendment decision 4): no env escape hatch, no retry short of the
    /// source being recreated for a new target.
    dmabuf_state: DmabufState,
    /// An `input = "desktop"` source's desktop unmixed so far (premultiplied BGRA): its frames
    /// are unmixed, not drawn.
    desktop: Option<Vec<u8>>,
    /// The damage of a frame that landed and no paint has read yet, empty for all of it. Its buffer is the
    /// source's only full-size one, so nothing more is requested until then.
    unread: Option<Vec<DamageRect>>,
    /// The last frame landed in the shm buffer, not the dma-buf one.
    shm: bool,
    /// Still reading the buffer that the next frame goes into.
    fence: Option<Rc<Fence>>,
    /// Shown at another size than its picture's while the compositor holds the buffer to read it from. An
    /// unchanged source never gives it back, so [`RESIZE_AFTER`] the request it is taken back.
    resized: bool,
    /// Its frame was destroyed to take the buffer back. The compositor lets go before it answers this.
    taking: Option<wl_callback::WlCallback>,
}

impl CaptureSource {
    fn new(node: &CaptureNode, protocol: Protocol) -> Self {
        CaptureSource {
            target: node.target.clone(),
            live: node.live,
            paint_cursor: node.paint_cursor,
            region: node.region,
            protocol,
            in_flight: false,
            last_request: None,
            deferred: false,
            captured: false,
            proto: None,
            failed: false,
            warned_missing_output: false,
            dmabuf: DmabufSwapchain::default(),
            dmabuf_state: DmabufState::Untried,
            desktop: None,
            unread: None,
            shm: false,
            fence: None,
            resized: false,
            taking: None,
        }
    }

    /// Whether its full-size buffer holds a frame a paint has yet to read, or will, or the GPU is reading one.
    fn reading(&self) -> bool {
        self.unread.is_some() || self.taking.is_some() || self.fence.as_ref().is_some_and(|fence| !fence.passed())
    }

    fn parked(&self) -> bool {
        matches!(&self.proto, Some(Proto::Ext(ext)) if ext.pending_done.is_some())
    }

    /// When it may request its next frame; `None` waits for an event or a paint.
    fn next_request(&self, now: Instant) -> Option<Instant> {
        if self.unread.is_some() || self.taking.is_some() {
            return None;
        }
        if self.in_flight {
            return self.last_request.filter(|_| self.resized).map(|last| last + RESIZE_AFTER);
        }
        if self.reading() {
            return Some(now + Duration::from_millis(1));
        }
        let paced = next_request_at(self.last_request, self.live.unwrap_or(f32::INFINITY));
        Some(paced.filter(|_| !self.parked()).unwrap_or(now))
    }

    /// Node IDs survive target replacement; only the current protocol objects may change it.
    fn owns(&self, proxy: &impl Proxy) -> bool {
        let id = proxy.id();
        match &self.proto {
            Some(Proto::Ext(ext)) => {
                ext.session.as_ref().is_some_and(|p| p.id() == id) || ext.frame.as_ref().is_some_and(|p| p.id() == id)
            }
            Some(Proto::Wlr(wlr)) => wlr.frame.as_ref().is_some_and(|p| p.id() == id),
            None => false,
        }
    }
}

/// Per-node capture sources for this generation's live `capture` nodes (ADR-0248).
pub(super) struct CaptureRegistry {
    backend: Backend,
    sources: HashMap<NodeId, CaptureSource>,
    /// Targets already warned as having no capture protocol, once each.
    warned_no_backend: HashSet<CaptureTarget>,
    /// `zwp_linux_dmabuf_v1`, only ever used for `create_params` (ADR-0248 amendment decision 1);
    /// `None` means this compositor cannot build a dma-buf `wl_buffer` at all.
    dmabuf_manager: Option<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1>,
    dmabuf_probe: DmabufProbe,
    /// Every shm frame is uploaded here to be read into its picture; as large as the largest.
    scratch: Option<ImageId>,
    /// Textures and `EGLImage`s a discarded buffer left behind, freed once the canvas's GL context is
    /// current (ADR-0039).
    pending_free: Vec<(khr::Image, ImageId, glow::NativeTexture)>,
    /// Each placed desktop read, by node (`desktop::Read`).
    desktops: HashMap<NodeId, desktop::Read>,
    /// Whether a window capture was already refused for the lock, warned once.
    warned_locked: bool,
}

impl CaptureRegistry {
    /// Binds each protocol the compositor offers; [`pick_protocol`] chooses per source.
    pub(super) fn bind(globals: &GlobalList, qh: &QueueHandle<App>) -> Self {
        let ext = globals.bind(qh, 1..=1, ()).ok();
        let outputs = globals.bind(qh, 1..=1, ()).ok();
        let windows = windows::Windows::bind(globals, qh);
        let wlr = globals.bind::<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1, _, _>(qh, 1..=3, ()).ok();
        let backend = Backend { ext, outputs, windows, wlr };
        let dmabuf_manager = globals.bind::<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, _, _>(qh, 2..=2, ()).ok();
        CaptureRegistry {
            backend,
            sources: HashMap::new(),
            warned_no_backend: HashSet::new(),
            dmabuf_manager,
            dmabuf_probe: DmabufProbe::default(),
            scratch: None,
            pending_free: Vec::new(),
            desktops: HashMap::new(),
            warned_locked: false,
        }
    }

    fn forget(&mut self, id: NodeId, cache: &mut CaptureCache) {
        if let Some(mut source) = self.sources.remove(&id) {
            self.pending_free.extend(source.dmabuf.take_textures());
            destroy_proto(source.proto);
            cache.forget(id);
        }
    }

    /// Matches `node`'s source to `protocol`, replacing one that differs; `None` when unsupported.
    fn reconcile_source(
        &mut self,
        node: &CaptureNode,
        protocol: Option<Protocol>,
        cache: &mut CaptureCache,
    ) -> Option<Protocol> {
        if self
            .sources
            .get(&node.node)
            .is_some_and(|source| source.target != node.target || Some(source.protocol) != protocol)
        {
            self.forget(node.node, cache);
        }
        let protocol = protocol?;
        let source = self.sources.entry(node.node).or_insert_with(|| CaptureSource::new(node, protocol));
        source.live = node.live;
        source.paint_cursor = node.paint_cursor;
        source.region = node.region;
        cache.set_target(node.node, node.target.clone());
        Some(protocol)
    }

    /// A stopped live output schedules recovery and keeps its last frame; a completed one-shot
    /// keeps its frame, and a closed window clears its texture and stays stopped (ADR-0298).
    fn stop(&mut self, id: NodeId, cache: &mut CaptureCache) {
        let Some(source) = self.sources.get_mut(&id) else { return };
        destroy_proto(source.proto.take());
        (source.in_flight, source.taking) = (false, None);
        if source.target.is_output() {
            source.deferred = source.live.is_some() && !source.failed;
            return;
        }
        source.failed = true;
        self.pause_window(id, cache);
    }

    /// Ends a window's capture and drops its picture. Its source stays, to know whether it closed.
    fn pause_window(&mut self, id: NodeId, cache: &mut CaptureCache) {
        let Some(source) = self.sources.get_mut(&id) else { return };
        destroy_proto(source.proto.take());
        (source.in_flight, source.taking) = (false, None);
        self.pending_free.extend(source.dmabuf.take_textures());
        source.dmabuf = DmabufSwapchain::default();
        if matches!(source.dmabuf_state, DmabufState::Shaped(_)) {
            source.dmabuf_state = DmabufState::Untried;
        }
        source.captured = false;
        source.deferred = false;
        source.unread = None;
        source.fence = None;
        cache.forget(id);
    }

    /// For the session lock: `request_frame` starts none of them again until it ends.
    pub(super) fn pause_windows(&mut self, cache: &mut CaptureCache) {
        for id in self.sources_where(|source| !source.target.is_output()) {
            self.pause_window(id, cache);
        }
    }

    /// The soonest a deferred source's cap allows its next request, for the loop's poll timeout.
    pub(super) fn next_request_deadline(&self) -> Option<Instant> {
        let now = Instant::now();
        self.sources.values().filter(|source| source.deferred).filter_map(|source| source.next_request(now)).min()
    }

    /// Gives a failed source another chance: an output topology change is the case decision 3's
    /// backoff exists for (unplug mid-capture), so it is also the signal to retry.
    pub(super) fn clear_failures(&mut self) {
        for source in self.sources.values_mut().filter(|source| source.target.is_output()) {
            source.failed = false;
            source.warned_missing_output = false;
        }
    }
}

impl App {
    /// Reconciles capture sources against this pass's `capture` nodes: drops ones no surface
    /// currently paints, creates ones newly appearing, and requests a frame for any idle source
    /// that wants one. Called after a repaint that drew, once `last_painted` has settled, and as a
    /// session lock starts and ends.
    pub(super) fn sync_captures(&mut self) {
        let mut wanted: HashMap<NodeId, CaptureNode> = HashMap::new();
        for surface in &self.surfaces {
            if let Some((_, list)) = &surface.last_painted {
                let mut nodes = Vec::new();
                list.capture_nodes(&mut nodes);
                for node in nodes {
                    wanted.insert(node.node, node);
                }
            }
        }
        self.desktop_captures(&mut wanted);

        let gone: Vec<NodeId> = self.captures.sources.keys().copied().filter(|id| !wanted.contains_key(id)).collect();
        for id in gone {
            self.captures.forget(id, &mut self.capture_cache);
        }

        let (has_ext, has_wlr) = (
            self.captures.backend.ext.is_some() && self.captures.backend.outputs.is_some(),
            self.captures.backend.wlr.is_some(),
        );
        let has_windows = self.captures.backend.ext.is_some() && self.captures.backend.windows.is_some();
        for (id, node) in wanted {
            let protocol = match &node.target {
                // ponytail: wlr only, which crops at the source. Upgrade path: crop ext's frame.
                CaptureTarget::Output(_) if self.captures.desktops.contains_key(&id) => {
                    has_wlr.then_some(Protocol::Wlr)
                }
                CaptureTarget::Output(_) => pick_protocol(node.region.is_some(), has_ext, has_wlr),
                CaptureTarget::Window(id) => {
                    (has_windows && shared::state::windows::capture_id(id).is_some()).then_some(Protocol::Ext)
                }
            };
            let Some(protocol) = self.captures.reconcile_source(&node, protocol, &mut self.capture_cache) else {
                if self.captures.warned_no_backend.insert(node.target.clone()) {
                    warn!("capture {}; drawing nothing", unsupported(&node.target, has_windows));
                }
                continue;
            };
            if self.captures.desktops.contains_key(&id)
                && let Some(source) = self.captures.sources.get_mut(&id)
            {
                source.desktop.get_or_insert_default();
            }
            let crop = match (protocol, node.region, &node.target) {
                (Protocol::Ext, Some(region), CaptureTarget::Output(name)) => {
                    self.wl_output_named(name).and_then(|output| self.output_state.info(&output)).map(|info| {
                        let (width, height) = info.logical_size.unwrap_or_default();
                        crop_fraction(region, (width as f32, height as f32))
                    })
                }
                _ => None,
            };
            self.capture_cache.set_crop(id, crop);
            let source = &self.captures.sources[&id];
            let wants = if source.in_flight {
                source.resized && source.taking.is_none()
            } else {
                node.live.is_some() || !source.captured || source.parked()
            };
            if !source.failed && wants {
                self.request_when_due(id);
            }
        }
        self.free_captures();
    }

    /// Requests `id`'s next frame now if its cap allows, else defers it to
    /// [`CaptureRegistry::next_request_deadline`].
    fn request_when_due(&mut self, id: NodeId) {
        let Some(source) = self.captures.sources.get_mut(&id) else { return };
        let now = Instant::now();
        source.deferred = source.next_request(now).is_none_or(|at| at > now);
        if source.deferred {
            return;
        }
        // Only a resized picture asks while a frame is out. A new session would not do: wlroots gives an
        // unchanged window's second one no frame.
        if source.in_flight {
            source.resized = false;
            destroy_frame(source.proto.as_mut());
            source.taking = Some(self.conn.display().sync(&self.queue_handle, id));
            return;
        }
        self.request_frame(id);
    }

    /// Requests every deferred frame whose cap now allows it. Called once per loop turn.
    pub(super) fn request_due_captures(&mut self) {
        let deferred: Vec<NodeId> =
            self.captures.sources.iter().filter(|(_, source)| source.deferred).map(|(id, _)| *id).collect();
        for id in deferred {
            self.request_when_due(id);
        }
    }

    /// The output named `name`, resolved like `panel.output` (ADR-0246).
    fn wl_output_named(&self, name: &str) -> Option<wl_output::WlOutput> {
        self.output_state.outputs().enumerate().find_map(|(index, output)| {
            let info = self.output_state.info(&output)?;
            (super::output::output_name(index, info.name.as_deref()) == name).then_some(output)
        })
    }

    /// Starts one capture request for `id`, whose pacing already said it wants one. An ext source
    /// with a live session of the same `paint_cursor` reuses it; anything else starts fresh.
    fn request_frame(&mut self, id: NodeId) {
        let Some(target) = self.captures.sources.get(&id).map(|source| source.target.clone()) else { return };
        let (output, window) = match &target {
            CaptureTarget::Output(name) => (self.wl_output_named(name), None),
            CaptureTarget::Window(name) => {
                (None, self.captures.backend.windows.as_ref().and_then(|windows| windows.handle(name)))
            }
        };
        if output.is_none() && window.is_none() {
            if let Some(source) = self.captures.sources.get_mut(&id)
                && !std::mem::replace(&mut source.warned_missing_output, true)
            {
                warn!("capture target `{}` is not available; drawing nothing", target.name());
            }
            return;
        }
        // Privacy, not taste, so no config can opt out: compositors keep serving a locked session's
        // windows, and a lock screen must not show them. Every request passes here.
        if window.is_some() && self.session_lock.is_some() {
            if !std::mem::replace(&mut self.captures.warned_locked, true) {
                warn!("no window is captured while the session is locked; its `capture` draws nothing");
            }
            return;
        }
        if let Some(read) = self.captures.desktops.get_mut(&id) {
            read.requests += 1;
        }
        let Some(source) = self.captures.sources.get_mut(&id) else { return };
        source.in_flight = true;
        source.last_request =
            Some(request_slot(source.last_request, source.live.unwrap_or(f32::INFINITY), Instant::now()));
        let (paint_cursor, protocol, region) = (source.paint_cursor, source.protocol, source.region);
        // `in_flight` was false, so no frame holds the session being replaced.
        if matches!(&source.proto, Some(Proto::Ext(ext)) if ext.paint_cursor != paint_cursor)
            && let Some(Proto::Ext(ext)) = source.proto.take()
            && let Some(session) = ext.session
        {
            session.destroy();
        }
        let existing_session = match &mut source.proto {
            Some(Proto::Ext(ext)) => ext.session.clone().map(|session| (session, ext.pending_done.take())),
            _ => None,
        };
        let qh = self.queue_handle.clone();

        match existing_session {
            Some((_, Some(offer))) => return self.apply_ext_done(id, offer),
            Some((session, None)) => return self.create_ext_frame(id, &session),
            None => {}
        }

        match (protocol, &self.captures.backend) {
            (Protocol::Ext, Backend { ext: Some(manager), outputs, windows, .. }) => {
                let capture_source = match (&output, &window, outputs, windows) {
                    (Some(output), _, Some(outputs), _) => outputs.create_source(output, &qh, id),
                    (_, Some(window), _, Some(windows)) => windows.sources.create_source(window, &qh, id),
                    _ => return,
                };
                let options = if paint_cursor {
                    ext_image_copy_capture_manager_v1::Options::PaintCursors
                } else {
                    ext_image_copy_capture_manager_v1::Options::empty()
                };
                let session = manager.create_session(&capture_source, options, &qh, id);
                capture_source.destroy();
                if let Some(source) = self.captures.sources.get_mut(&id) {
                    source.proto =
                        Some(Proto::Ext(ExtProto { session: Some(session), paint_cursor, ..Default::default() }));
                }
            }
            (Protocol::Wlr, Backend { wlr: Some(manager), .. }) => {
                let Some(output) = output else { return };
                let overlay_cursor = i32::from(paint_cursor);
                let frame = match region {
                    // Output-logical pixels; the compositor scales to buffer pixels and clips.
                    Some(r) => manager.capture_output_region(
                        overlay_cursor,
                        &output,
                        r.x.round() as i32,
                        r.y.round() as i32,
                        r.width.round().max(1.0) as i32,
                        r.height.round().max(1.0) as i32,
                        &qh,
                        id,
                    ),
                    None => manager.capture_output(overlay_cursor, &output, &qh, id),
                };
                if let Some(source) = self.captures.sources.get_mut(&id) {
                    // A fresh `Proto::Wlr` only when none exists yet: overwriting it every
                    // request drops the negotiated buffer and reallocates its pool per frame.
                    if !matches!(source.proto, Some(Proto::Wlr(_))) {
                        source.proto = Some(Proto::Wlr(WlrProto::default()));
                    }
                    if let Some(Proto::Wlr(wlr)) = source.proto.as_mut() {
                        wlr.frame = Some(frame);
                    }
                }
            }
            _ => {}
        }
    }

    fn request_next_if_live(&mut self, id: NodeId) {
        if self.captures.sources.get(&id).is_some_and(|source| source.live.is_some()) {
            self.request_when_due(id);
        }
    }
}

/// Why no protocol captures `target`. With the window protocols there, only the id can be short of one.
fn unsupported(target: &CaptureTarget, has_windows: bool) -> String {
    let (kind, why) = match target {
        CaptureTarget::Output(_) => ("output", "no supported capture protocol"),
        CaptureTarget::Window(_) if has_windows => ("window", "no capture id from this compositor"),
        CaptureTarget::Window(_) => ("window", "no supported capture protocol"),
    };
    format!("{kind} `{}` has {why}", target.name())
}

/// Destroys an outstanding frame before its session: left alive, its `Failed` would reach whatever
/// source takes the same `NodeId` next.
fn destroy_proto(mut proto: Option<Proto>) {
    destroy_frame(proto.as_mut());
    if let Some(Proto::Ext(ExtProto { session: Some(session), .. })) = proto {
        session.destroy();
    }
}

fn destroy_frame(proto: Option<&mut Proto>) {
    match proto {
        Some(Proto::Ext(ext)) => {
            ext.damage.clear();
            ext.transform = None;
            ext.frame.take().iter().for_each(ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1::destroy);
        }
        Some(Proto::Wlr(wlr)) => {
            wlr.damage.clear();
            wlr.frame.take().iter().for_each(zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1::destroy);
        }
        None => {}
    }
}

/// The buffer of a destroyed frame is back, holding the last frame that landed: the next paint reads it again.
///
/// ponytail: niri and Hyprland let go of the frame, not of a copy they already gave the GPU, and only Mesa makes
/// the read wait for that. Upgrade path: hold the read back a few ms, if a torn preview shows up on NVIDIA.
impl Dispatch<wl_callback::WlCallback, NodeId> for App {
    fn event(
        app: &mut Self,
        proxy: &wl_callback::WlCallback,
        _: wl_callback::Event,
        id: &NodeId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(source) = app.captures.sources.get_mut(id) else { return };
        if source.taking.take_if(|taking| taking == proxy).is_some() {
            source.in_flight = false;
            source.unread = Some(Vec::new());
            app.capture_cache.invalidate(*id);
        }
    }
}

// The three manager globals have no events of their own; request-only.
delegate_noop!(App: ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1);
delegate_noop!(App: ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(App: zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1);

/// Marks `id`'s source failed (ADR-0248 decision 3's backoff): idle and warned once. Outputs retry on topology changes; windows need a new target or node. Shared by the ext and wlr `Failed` handlers.
fn fail_source(captures: &mut CaptureRegistry, id: &NodeId) {
    let Some(source) = captures.sources.get_mut(id) else { return };
    match source.proto.as_mut() {
        Some(Proto::Ext(ext)) => {
            ext.damage.clear();
            ext.transform = None;
            ext.frame = None;
            ext.pending_done = None;
        }
        Some(Proto::Wlr(wlr)) => {
            wlr.damage.clear();
            wlr.frame = None;
        }
        None => {}
    }
    source.in_flight = false;
    if !source.failed {
        warn!("capture on `{}` failed; pausing capture", source.target.name());
    }
    source.failed = true;
}

/// A frame landed: drops its handle, and leaves the frame for the next paint to read. One whose dma-buf is
/// drawn as it is needs no reading. Shared by the ext and wlr `Ready` handlers.
fn land_ready_frame(captures: &mut CaptureRegistry, cache: &mut CaptureCache, id: &NodeId) {
    let Some(source) = captures.sources.get_mut(id) else { return };
    let (dmabuf, damage, buffer) = match source.proto.as_mut() {
        Some(Proto::Ext(ext)) => {
            ext.frame = None;
            (source.dmabuf_state.shape().is_some(), std::mem::take(&mut ext.damage), &mut ext.buffer)
        }
        Some(Proto::Wlr(wlr)) => {
            wlr.frame = None;
            (wlr.dmabuf_active, std::mem::take(&mut wlr.damage), &mut wlr.buffer)
        }
        None => return,
    };
    source.captured = true;
    source.in_flight = false;
    source.resized = false;
    source.shm = !dmabuf;
    if dmabuf {
        // The other path's full-size buffer.
        *buffer = None;
        source.dmabuf.advance();
        if cache.borrows(*id)
            && let Some((image, shape)) = source.dmabuf.front().and_then(|front| Some((front.image()?, front.shape())))
        {
            let size = (shape.width, shape.height);
            cache.install(*id, image, size, size, false);
            return cache.invalidate(*id);
        }
    } else if let Some(negotiated) = buffer {
        negotiated.landed = true;
        match (source.desktop.as_mut(), captures.desktops.get_mut(id)) {
            // A settled desktop drops to the idle rate; the repaint a change causes restores it.
            (Some(known), Some(read)) => {
                if !desktop::stage(cache, *id, negotiated, known, read) {
                    source.live = Some(desktop::DESKTOP_IDLE_FPS);
                }
                return;
            }
            (Some(_), None) => return,
            (None, _) => {}
        }
    }
    source.unread = Some(damage);
    cache.invalidate(*id);
}

/// A frame failed on `buffer_constraints` (a resize): the `Done` parked behind it is a
/// renegotiation, not a failure. Returns that offer, or `None` after re-arming normal pacing.
fn constraints_changed(captures: &mut CaptureRegistry, id: &NodeId) -> Option<DoneOffer> {
    let source = captures.sources.get_mut(id)?;
    let Some(Proto::Ext(ext)) = source.proto.as_mut() else { return None };
    ext.damage.clear();
    ext.transform = None;
    ext.frame = None;
    let offer = ext.pending_done.take();
    // The offer's frame keeps `in_flight` until it lands.
    source.in_flight = offer.is_some();
    // Its buffer is new, so there is no frame in it to take back.
    source.resized = false;
    offer
}

#[cfg(test)]
mod tests {
    use wayland_client::EventQueue;
    use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1;

    use super::*;
    use crate::wayland::test_support::MockWayland;

    /// The node every [`Wire`] captures.
    pub(super) const ID: NodeId = NodeId::test(7);

    pub(super) const XRGB: u32 = wl_shm::Format::Xrgb8888 as u32;

    /// An `App` on the wire mock with every capture global bound by hand (the mock advertises none
    /// and answers nothing; events come from [`Wire::send`]), and a source for one capture node.
    pub(super) struct Wire {
        pub(super) app: App,
        queue: EventQueue<App>,
        pub(super) mock: MockWayland,
        pub(super) dmabuf: zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
        _dir: tempfile::TempDir,
    }

    impl Wire {
        /// Captures the mock's `TEST` output as [`ID`] over `protocol`, its first frame requested.
        pub(super) fn new(protocol: Protocol, live: Option<f32>) -> Self {
            let mut wire = Self::with(protocol, &capture_node(ID, CaptureTarget::Output("TEST".into()), live));
            wire.app.request_frame(ID);
            wire.settle();
            wire
        }

        /// `node`'s source over `protocol`, nothing requested yet.
        pub(super) fn with(protocol: Protocol, node: &CaptureNode) -> Self {
            let mut wire =
                Self::over(r#"return panel { id = "bar", layer = "top", output = "TEST", width = 100, height = 32 }"#);
            let app = &mut wire.app;
            assert!(app.captures.reconcile_source(node, Some(protocol), &mut app.capture_cache).is_some());
            wire
        }

        /// `config`'s app with every capture protocol but the window ones bound.
        pub(super) fn over(config: &str) -> Self {
            let (mut app, _dir, queue, mock) = App::test_app_with_wire(config);
            let qh = app.queue_handle.clone();
            let registry = app.registry_state.registry().clone();
            let dmabuf: zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1 = registry.bind(90, 3, &qh, ());
            app.captures.dmabuf_manager = Some(dmabuf.clone());
            app.captures.backend.ext = Some(registry.bind(91, 1, &qh, ()));
            app.captures.backend.outputs = Some(registry.bind(92, 1, &qh, ()));
            app.captures.backend.wlr = Some(registry.bind(93, 3, &qh, ()));
            Wire { app, queue, mock, dmabuf, _dir }
        }

        /// Requests made while dispatching follow the first roundtrip's `sync`; the second is the
        /// barrier that puts them in the wire log.
        pub(super) fn settle(&mut self) {
            for _ in 0..2 {
                self.queue.roundtrip(&mut self.app).expect("the mock keeps the connection");
            }
        }

        /// Sends one event of `u32` arguments to `object` and dispatches it.
        pub(super) fn send(&mut self, object: u32, opcode: u16, args: &[u32]) {
            let payload: Vec<u8> = args.iter().flat_map(|arg| arg.to_ne_bytes()).collect();
            self.mock.send(object, opcode, &payload);
            self.settle();
        }

        /// What a paint that read the landed frame, and the loop's next turn, do.
        pub(super) fn read(&mut self) {
            self.source_mut().unread = None;
            self.app.request_due_captures();
            self.settle();
        }

        /// Every request on `object` so far, as `(opcode, first argument)`.
        pub(super) fn requests(&self, object: u32) -> Vec<(u16, u32)> {
            let log = self.mock.requests.lock().unwrap();
            log.iter().filter(|&&(o, ..)| o == object).map(|&(_, op, arg)| (op, arg)).collect()
        }

        pub(super) fn source(&self) -> &CaptureSource {
            &self.app.captures.sources[&ID]
        }

        pub(super) fn source_mut(&mut self) -> &mut CaptureSource {
            self.app.captures.sources.get_mut(&ID).unwrap()
        }

        pub(super) fn ext(&self) -> &ExtProto {
            match &self.source().proto {
                Some(Proto::Ext(ext)) => ext,
                _ => panic!("not an ext source"),
            }
        }

        pub(super) fn wlr(&mut self) -> &mut WlrProto {
            match &mut self.source_mut().proto {
                Some(Proto::Wlr(wlr)) => wlr,
                _ => panic!("not a wlr source"),
            }
        }

        /// A dma-buf back slot of `shape` for the source, its params awaiting the compositor's answer.
        pub(super) fn pending_slot(&mut self, shape: DmabufShape) -> ZwpLinuxBufferParamsV1 {
            let params = self.dmabuf.create_params(&self.app.queue_handle.clone(), ID);
            let source = self.source_mut();
            source.dmabuf_state = DmabufState::Shaped(shape);
            source.dmabuf = DmabufSwapchain::pending_for_test(shape, params.clone());
            params
        }
    }

    /// A proxy's wire id.
    pub(super) fn id(proxy: Option<&impl Proxy>) -> u32 {
        proxy.expect("a live protocol object").id().protocol_id()
    }

    // Ext session events: `buffer_size` 0, `shm_format` 1, `dmabuf_format` 3, `done` 4, `stopped` 5;
    // requests: `create_frame` 0, `destroy` 1.
    pub(super) fn session(w: &Wire) -> u32 {
        id(w.ext().session.as_ref())
    }

    pub(super) fn frame(w: &Wire) -> u32 {
        id(w.ext().frame.as_ref())
    }

    pub(super) fn buffer(w: &Wire) -> u32 {
        id(w.ext().buffer.as_ref().map(|negotiated| negotiated.buffer.wl_buffer()))
    }

    /// The ext session's offer of a `width` x `height` XRGB shm buffer, then `done`.
    pub(super) fn offer(w: &mut Wire, width: u32, height: u32) {
        let session = session(w);
        w.send(session, 0, &[width, height]);
        w.send(session, 1, &[XRGB]);
        w.send(session, 4, &[]);
    }

    fn registry() -> CaptureRegistry {
        CaptureRegistry {
            backend: Backend { ext: None, outputs: None, windows: None, wlr: None },
            sources: HashMap::new(),
            warned_no_backend: HashSet::new(),
            dmabuf_manager: None,
            dmabuf_probe: DmabufProbe::Pending,
            scratch: None,
            pending_free: Vec::new(),
            desktops: HashMap::new(),
            warned_locked: false,
        }
    }

    pub(super) fn capture_node(node: NodeId, target: CaptureTarget, live: Option<f32>) -> CaptureNode {
        CaptureNode { node, target, live, paint_cursor: false, region: None }
    }

    #[test]
    fn switching_capture_targets_retires_old_pixels_even_when_the_new_backend_is_missing() {
        let mut registry = registry();
        let mut cache = CaptureCache::default();
        let mut node = capture_node(NodeId::test(7), CaptureTarget::Output("DP-1".into()), Some(30.0));
        assert!(registry.reconcile_source(&node, Some(Protocol::Wlr), &mut cache).is_some());
        registry.sources.get_mut(&node.node).unwrap().captured = true;
        node.target = CaptureTarget::Window("0xa11ce".into());
        assert!(registry.reconcile_source(&node, None, &mut cache).is_none());
        assert!(registry.sources.is_empty());
        assert_eq!(cache.poll(), [node.node]);
        assert!(registry.reconcile_source(&node, None, &mut cache).is_none());
        assert!(cache.poll().is_empty(), "an unsupported target cannot create a repaint loop");
        assert!(registry.reconcile_source(&node, Some(Protocol::Ext), &mut cache).is_some());
        assert!(!registry.sources[&node.node].captured);
        registry.sources.get_mut(&node.node).unwrap().failed = true;
        registry.clear_failures();
        assert!(registry.sources[&node.node].failed, "an output change must not revive a closed window address");
        node.target = CaptureTarget::Window("0xb0b".into());
        assert!(registry.reconcile_source(&node, Some(Protocol::Ext), &mut cache).is_some());
        assert!(!registry.sources[&node.node].failed);
        assert_eq!(registry.sources[&node.node].live, Some(30.0));
    }

    /// Live output recovery needs a poll deadline even when no surface repaints; completed
    /// one-shots keep their frame, and stopped windows clear it (ADR-0298).
    #[test]
    fn a_stopped_output_restarts_and_a_stopped_window_stays_stopped() {
        for live in [Some(30.0), Some(f32::INFINITY), None] {
            let mut registry = registry();
            let mut cache = CaptureCache::default();
            let output = NodeId::test(1);
            let window = NodeId::test(2);
            let last_request = Instant::now();
            for (node, target) in
                [(output, CaptureTarget::Output("DP-1".into())), (window, CaptureTarget::Window("0xa11ce".into()))]
            {
                let node = capture_node(node, target, live);
                assert!(registry.reconcile_source(&node, Some(Protocol::Ext), &mut cache).is_some());
                let source = registry.sources.get_mut(&node.node).unwrap();
                source.captured = true;
                source.in_flight = true;
                source.last_request = Some(last_request);
                source.proto = Some(Proto::Ext(ExtProto::default()));
            }
            registry.stop(output, &mut cache);
            let source = &registry.sources[&output];
            assert!(source.proto.is_none() && !source.in_flight);
            assert!(!source.failed && source.captured);
            assert_eq!(source.deferred, live.is_some(), "only a live output schedules recovery");
            assert_eq!(
                registry.next_request_deadline(),
                live.and_then(|fps| next_request_at(Some(last_request), fps)),
                "an idle loop wakes at the capture's cap without a repaint"
            );
            assert!(cache.poll().is_empty(), "the last output frame stays on screen");
            registry.stop(window, &mut cache);
            let source = &registry.sources[&window];
            assert!(source.proto.is_none() && !source.in_flight);
            assert!(source.failed && !source.captured);
            assert!(!source.deferred, "a closed window cannot schedule recovery");
            assert_eq!(cache.poll(), [window], "a closed window's pixels are retired");
            registry.sources.get_mut(&output).unwrap().failed = true;
            registry.stop(output, &mut cache);
            assert_eq!(registry.next_request_deadline(), None, "other failures keep topology-change backoff");
        }
    }

    #[derive(Default)]
    struct Probe;
    delegate_noop!(Probe: ignore wayland_client::protocol::wl_registry::WlRegistry);
    delegate_noop!(Probe: ignore wl_output::WlOutput);
    delegate_noop!(Probe: zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1);
    delegate_noop!(Probe: ignore zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1);
    delegate_noop!(Probe: ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1);
    delegate_noop!(Probe: ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1);
    delegate_noop!(Probe: ext_image_capture_source_v1::ExtImageCaptureSourceV1);
    delegate_noop!(Probe: ignore ext_image_copy_capture_session_v1::ExtImageCopyCaptureSessionV1);
    delegate_noop!(Probe: ignore ext_image_copy_capture_frame_v1::ExtImageCopyCaptureFrameV1);

    /// A frame left alive after its source is replaced would deliver `Failed` to the new source
    /// under the same `NodeId`. Reads the requests off the wire as `(object id, opcode)`.
    #[test]
    fn tearing_down_a_proto_destroys_its_outstanding_frames_before_the_session() {
        use std::io::Read;
        use wayland_client::Proxy;
        let (client, mut server) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(client).unwrap();
        let qh = conn.new_event_queue::<Probe>().handle();
        let registry = conn.display().get_registry(&qh, ());
        let output: wl_output::WlOutput = registry.bind(1, 1, &qh, ());
        let wlr: zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1 = registry.bind(2, 1, &qh, ());
        let ext: ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1 = registry.bind(3, 1, &qh, ());
        let sources: ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1 =
            registry.bind(4, 1, &qh, ());
        let session = ext.create_session(
            &sources.create_source(&output, &qh, ()),
            ext_image_copy_capture_manager_v1::Options::empty(),
            &qh,
            (),
        );
        let ext_frame = session.create_frame(&qh, ());
        let wlr_frame = wlr.capture_output(0, &output, &qh, ());
        let (ext_frame_id, session_id, wlr_frame_id) =
            (ext_frame.id().protocol_id(), session.id().protocol_id(), wlr_frame.id().protocol_id());
        conn.flush().unwrap();
        let mut sink = vec![0; 1 << 16];
        server.set_nonblocking(true).unwrap();
        let _ = server.read(&mut sink);

        let node = capture_node(NodeId::test(3), CaptureTarget::Window("0xa11ce".into()), None);
        let mut source = CaptureSource::new(&node, Protocol::Ext);
        source.proto = Some(Proto::Ext(ExtProto {
            session: Some(session.clone()),
            frame: Some(ext_frame.clone()),
            ..Default::default()
        }));
        assert!(source.owns(&session));
        assert!(source.owns(&ext_frame));
        source.proto = Some(Proto::Wlr(WlrProto { frame: Some(wlr_frame.clone()), ..Default::default() }));
        assert!(!source.owns(&session), "old-session negotiation/stopped events are ignored");
        assert!(!source.owns(&ext_frame), "old-frame ready/failed events are ignored");
        assert!(source.owns(&wlr_frame));
        source.proto = None;
        assert!(!source.owns(&wlr_frame), "closed sources ignore late callbacks");
        let ext_proto = ExtProto { session: Some(session), frame: Some(ext_frame), ..Default::default() };
        destroy_proto(Some(Proto::Ext(ext_proto)));
        destroy_proto(Some(Proto::Wlr(WlrProto { frame: Some(wlr_frame), ..Default::default() })));
        conn.flush().unwrap();
        let read = server.read(&mut sink).unwrap();
        let mut sent = Vec::new();
        let mut at = 0;
        while at + 8 <= read {
            let word = |i: usize| u32::from_ne_bytes(sink[i..i + 4].try_into().unwrap());
            sent.push((word(at), word(at + 4) & 0xffff));
            at += (word(at + 4) >> 16) as usize;
        }
        // ext frame `destroy` is opcode 0, session `destroy` 1, wlr frame `destroy` 1.
        assert_eq!(sent, vec![(ext_frame_id, 0), (session_id, 1), (wlr_frame_id, 1)]);
    }

    /// Window contents never reach a lock screen: asking for the lock ends every window capture and
    /// drops its picture, and none starts, on the lock or elsewhere, until the lock is gone.
    #[test]
    fn no_window_is_captured_or_kept_while_this_shell_holds_the_lock() {
        let (_egl, mut painter) = crate::layout::paint::test_painter(8, 8).expect("a picture needs headless EGL");
        for denied in [false, true] {
            let mut w = Wire::over(
                r#"local function preview() return capture { window = "8:7f3a", live = true, width = 9, height = 9 } end
                return {
                    panel { id = "bar", layer = "top", output = "TEST", width = 100, height = 32,
                        child = row { children = { preview(), capture { output = "TEST", width = 9, height = 9 } } } },
                    lock { id = "lock", child = column { children = {
                        textfield { secure_submit = { capability = "lock", action = "authenticate" } },
                        rect { opacity = 0.5, children = { preview() } } } } },
                }"#,
            );
            let toplevels = w.bind_windows(false);
            w.send_toplevel(toplevels, 0xff00_0000, b"7f3a");
            let window = |w: &Wire| {
                let mut found = w.app.captures.sources.iter().filter(|(_, source)| !source.target.is_output());
                found.next().map(|(id, source)| (*id, source.in_flight || source.proto.is_some()))
            };
            let qh = w.app.queue_handle.clone();
            let at = |w: &Wire, name| w.app.surfaces.iter().position(|s| s.surface_id == name).unwrap();
            let (bar, lock) = (at(&w, "bar@TEST"), at(&w, "lock@TEST"));
            w.app.painted_for_test(bar);
            w.app.sync_captures();
            let (node, true) = window(&w).expect("a preview") else { panic!("not capturing") };
            // Only dropping the picture resets it.
            w.app.capture_cache.set_transform(node, wl_output::Transform::_180);
            let image = crate::image::capture::empty_image(painter.canvas_mut(), (8, 8)).unwrap();
            w.app.capture_cache.install(node, image, (64, 64), (8, 8), true);
            let shape = DmabufShape { width: 64, height: 64, format: FormatModifier { fourcc: 0, modifier: 0 } };
            let params = w.dmabuf.create_params(&w.app.queue_handle.clone(), node);
            let source = w.app.captures.sources.get_mut(&node).unwrap();
            source.dmabuf = DmabufSwapchain::pending_for_test(shape, params);
            source.dmabuf.advance();
            source.unread = Some(Vec::new());

            w.app.set_session_lock(&qh, shared::SetSessionLock { locked: true, id: 1 });
            assert_eq!(window(&w), Some((node, false)), "asking is enough: `locked` may arrive after the first frame");
            assert_eq!(w.app.capture_cache.transform(node), wl_output::Transform::Normal, "its picture is gone");
            assert!(w.app.capture_cache.get(node).is_none() && w.app.capture_cache.owes_free());
            let source = &w.app.captures.sources[&node];
            assert!(source.dmabuf.front().is_none() && source.unread.is_none(), "and so is its full-size frame");
            assert!(w.app.captures.sources.values().any(|s| s.target.is_output() && s.in_flight), "outputs go on");
            assert!(w.app.captures.warned_locked);
            w.app.painted_for_test(lock);
            w.app.sync_captures();
            w.send_toplevel(toplevels, 0xff00_0001, b"7f3a");
            w.app.request_due_captures();
            let windows = |w: &Wire| w.app.captures.sources.values().filter(|s| !s.target.is_output()).count();
            assert_eq!(windows(&w), 2, "the lock's own preview is known");
            let started = |w: &Wire| {
                w.app.captures.sources.values().any(|s| !s.target.is_output() && (s.in_flight || s.proto.is_some()))
            };
            assert!(!started(&w), "and nothing starts it");

            w.settle();
            if denied {
                w.mock.send_lock_finished();
            } else {
                w.mock.send_lock_locked();
                w.settle();
                assert!(!started(&w));
                w.app.set_session_lock(&qh, shared::SetSessionLock { locked: false, id: 1 });
            }
            w.settle();
            assert!(w.app.captures.sources[&node].in_flight, "the panel's preview is back");
        }
    }

    /// No other surface has to paint for a destroyed one's captures to end.
    #[test]
    fn a_destroyed_surface_ends_its_captures_and_leaves_the_others() {
        let mut w = Wire::over(
            r#"local function bar(id) return panel { id = id, layer = "top", output = "TEST", width = 100, height = 32,
                    child = capture { output = "TEST", live = true, width = 9, height = 9 } } end
                return { bar("kept"), bar("closed") }"#,
        );
        for index in 0..2 {
            w.app.painted_for_test(index);
        }
        w.app.sync_captures();
        assert_eq!(w.app.captures.sources.len(), 2);
        let closed = w.app.surfaces.iter().position(|s| s.surface_id == "closed@TEST").unwrap();
        w.app.drop_role_object(closed);
        assert_eq!(w.app.captures.sources.len(), 1);
    }

    /// A closed window's id may be reused, so its preview stays stopped through a lock, whether it closed
    /// before or during it.
    #[test]
    fn a_window_that_closed_stays_stopped_after_the_lock() {
        for closes_first in [true, false] {
            let mut w = Wire::over(
                r#"return {
                    panel { id = "bar", layer = "top", output = "TEST", width = 100, height = 32,
                        child = capture { window = "8:7f3a", live = true, width = 9, height = 9 } },
                    lock { id = "lock", child = textfield {
                        secure_submit = { capability = "lock", action = "authenticate" } } },
                }"#,
            );
            let toplevels = w.bind_windows(false);
            w.send_toplevel(toplevels, 0xff00_0000, b"7f3a");
            let bar = w.app.surfaces.iter().position(|s| s.surface_id == "bar@TEST").unwrap();
            w.app.painted_for_test(bar);
            w.app.sync_captures();
            let qh = w.app.queue_handle.clone();
            if closes_first {
                w.send(0xff00_0000, 0, &[]);
            }
            w.app.set_session_lock(&qh, shared::SetSessionLock { locked: true, id: 1 });
            w.settle();
            if !closes_first {
                w.send(0xff00_0000, 0, &[]);
            }
            w.send_toplevel(toplevels, 0xff00_0001, b"7f3a");
            w.mock.send_lock_finished();
            w.settle();
            w.app.sync_captures();
            assert!(!w.app.captures.sources.values().any(|source| source.in_flight), "closed first: {closes_first}");
        }
    }

    /// labwc offers the protocols, but its window ids name no capture: that is the missing backend, not
    /// a missing window. A lock with no preview to refuse stays quiet.
    #[test]
    fn a_window_without_a_capture_id_has_no_backend_and_an_unused_lock_rule_no_warning() {
        let mut w = Wire::over(
            r#"return {
                panel { id = "bar", layer = "top", output = "TEST", width = 100, height = 32,
                    child = capture { window = "wlr8:", width = 9, height = 9 } },
                lock { id = "lock", child = textfield {
                    secure_submit = { capability = "lock", action = "authenticate" } } },
            }"#,
        );
        w.bind_windows(false);
        let bar = w.app.surfaces.iter().position(|s| s.surface_id == "bar@TEST").unwrap();
        w.app.painted_for_test(bar);
        let qh = w.app.queue_handle.clone();
        w.app.set_session_lock(&qh, shared::SetSessionLock { locked: true, id: 1 });
        assert!(!w.app.captures.warned_locked, "it could not be captured unlocked either");
        assert!(w.app.captures.sources.is_empty());
        assert!(w.app.captures.warned_no_backend.contains(&CaptureTarget::Window("wlr8:".into())));
    }

    #[test]
    fn a_refused_capture_says_whether_the_compositor_or_the_window_falls_short() {
        let window = CaptureTarget::Window("12:".into());
        assert_eq!(unsupported(&window, true), "window `12:` has no capture id from this compositor");
        assert_eq!(unsupported(&window, false), "window `12:` has no supported capture protocol");
        let output = CaptureTarget::Output("DP-1".into());
        assert_eq!(unsupported(&output, true), "output `DP-1` has no supported capture protocol");
    }
}
