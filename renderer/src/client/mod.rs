//! The Wayland thread's half: [`RendererClient`], which services each frame `socket::pump`
//! decodes.

mod frame;
mod reset;
mod resolve;
mod scroll;

pub use frame::FrameOutcome;

use std::collections::HashMap;
use std::path::PathBuf;

use shared::{RendererFrame, debug, error, warn};
use tokio::sync::mpsc;

use crate::layout::instance::SurfaceInstance;
use crate::layout::node::SurfaceSpec;
use crate::layout::{self, Scene};
use crate::lua::capability::{CapabilityHandle, CommandSender};
use crate::lua::file::FileRegistry;
use crate::lua::palette::PaletteRegistry;
use crate::lua::process::ProcessRegistry;
use crate::lua::signal::DirtyFlag;
use crate::lua::surfaces::evaluate_and_specs;
use crate::lua::{self, Loader};
use crate::text::shaping::ShapingHandle;

/// The registries whose calls finish on another thread.
struct OffThread {
    palette: PaletteRegistry,
    file: FileRegistry,
}

/// Reload state. `applied_specs` is the applied declaration set, empty before any evaluation.
/// `pending` holds an evaluation until the Wayland loop applies it. `applied_output` is ADR-0044 decision 2's re-resolve
/// target, retained so pushes skip `shell.lua`. mlua 0.12's `ValueRef` holds `WeakLua`: a retained
/// `mlua::Value` does not keep Lua alive and `ValueRef::to_pointer` panics after death, so Rust
/// field-drop order must keep `Lua` last (see [`RendererClient`]).
struct ReloadState {
    applied_specs: Vec<SurfaceSpec>,
    applied_output: Option<lua::LoadOutput>,
    pending: Option<(lua::LoadOutput, Vec<SurfaceSpec>)>,
}

/// Every `on_change` handler registered, held while the next evaluation runs.
struct ChangeHandlers {
    pushed: Vec<(CapabilityHandle, Vec<mlua::Function>)>,
    states: lua::signal::StateHandlers,
}

/// One generation's Lua side: VM, retained scene, live signals, and reload state. Deliberately
/// `!Send`; `crate::wayland::App` owns it directly (ADR-0039), so closures, reconcile, and EGL
/// need no channel hop. **Field order is load-bearing: `loader` must stay last**. Most fields hold
/// `mlua::Value`s whose `WeakLua` does not keep the VM alive; moving `loader` first drops Lua
/// before them and panics (see [`ReloadState`]).
pub struct RendererClient {
    shell_lua_path: PathBuf,
    scene: Scene,
    /// `(surface, output)` pairs resolved by `expand_instances`, shared by
    /// [`Self::apply_instances`], [`Self::handle_apply_pending`], and
    /// [`Self::re_resolve_if_dirty`].
    instances: Vec<SurfaceInstance>,
    /// Whether this process holds or requested a lock. Arms
    /// [`crate::layout::secure_submit::lock_stays_authenticatable`]: a lock's fingerprint
    /// is only its `id`, so editing `child` rebuilds nothing and
    /// reloads in place; deleting the password while locked would leave only a VT switch. Written
    /// by `crate::wayland::App::set_session_lock` and teardown. **A `bool`, not instance ids**:
    /// hotplug replaces instances, so the veto reads [`Self::instances`].
    holds_session_lock: bool,
    /// Whether the last pass was the one follow-up a layout measurement earns. A changed
    /// measurement in that pass gets no second follow-up unless a write from elsewhere joined it, so
    /// a binding fed by its own measurement settles or stops, never spins.
    layout_follow_up: bool,
    /// Clone of `crate::wayland::App`'s `ShapingHandle`: one worker and font set per process
    /// (ADR-0023).
    shaping: ShapingHandle,
    /// Capability handles keyed by `StateSnapshot.capability` (ADR-0029), seeded from
    /// `shared::Capability::ALL` (ADR-0037).
    capabilities: HashMap<String, CapabilityHandle>,
    /// Cloned into every `lua::capability::Capability`.
    /// Also this client's outbound half: [`CommandSender::frames`] hands out the Renderer ->
    /// Supervisor sender that socket-thread `socket::pump` drains to the wire.
    ///
    /// ponytail: unbounded, and deliberately so for now. `send` is called from synchronous Wayland
    /// dispatch callbacks, which cannot await, so backpressure is not available here; and
    /// `try_send` dropping a `SecureSubmit` would lose a password mid-unlock rather than delay it.
    /// The ceiling is therefore a config that produces frames faster than the socket drains.
    /// Upgrade path: give the callbacks a non-blocking handoff to an async sender that can park,
    /// so the bound lands on the queue instead of on the callback. Bounding this channel as it
    /// stands would trade a memory bug for a correctness one.
    commands: CommandSender,
    rescue_handle: CapabilityHandle,
    /// Renderer-sourced `mantle.screens` handle (ADR-0041 decision 2), not in `capabilities`.
    screens_handle: CapabilityHandle,
    /// `screens_handle`'s JSON mirror for [`Self::set_screens`] change detection.
    screens_payload: serde_json::Value,
    /// Each non-empty `request_id` a [`shared::SecureAction::binds_request`] capability last pushed.
    pub(crate) request_ids: std::collections::HashMap<shared::Capability, String>,
    /// `rescue_handle`'s mirror for [`Self::set_rescue_state`] no-op detection.
    rescue_state: (bool, String),
    /// The rescue is `applied_output`'s own apply failure, so a re-resolve that applies clears it.
    /// Any other rescue waits for the next applied evaluation.
    rescue_is_applied_output: bool,
    /// Rescue flips since the last pass a write joined, each owing another up to a cap.
    rescue_flips: u8,
    process_registry: ProcessRegistry,
    off_thread: OffThread,
    /// Renderer-sourced `mantle.idle` threshold callbacks (ADR-0032).
    idle_registry: crate::lua::idle::IdleRegistry,
    /// Scene-dirty flag (ADR-0044 decision 2), cloned into every handed-out `LiveSignalHandle`.
    dirty: DirtyFlag,
    /// Instance IDs narrowed during the last dirty re-resolve, or `None` if full resolve.
    last_resolved: Option<Vec<String>>,
    /// The last dirty re-resolve's failure and its unlogged repeats; `None` once a pass applies.
    re_resolve_failure: Option<(String, u32)>,
    state: ReloadState,
    /// Each shown declared surface's `reset_on_close` list, from the evaluation that showed it, so
    /// a reload that removes the surface still knows what to write back (ADR-0289).
    shown_resets: HashMap<String, Vec<lua::signal::Signal>>,
    /// A reset, a moved layout measurement or rescue wrote after this turn's pass, so the loop owes
    /// another before it sleeps.
    owes_pass: bool,
    /// Last, load-bearing; see the struct docs.
    loader: Loader,
}

impl RendererClient {
    /// Builds one generation's VM, rescue signal, `process` registry, and seeded capability signals
    /// on the calling thread. `crate::wayland::run` calls it, never the socket thread: `mlua::Lua`
    /// is `!Send` and must be built where it runs (ADR-0039). Failure is fatal; no VM means no
    /// `shell.lua` evaluation or screen output.
    pub fn start(
        shaping: ShapingHandle,
        outbound_tx: mpsc::UnboundedSender<RendererFrame>,
        generation_id: u32,
        waker: crate::wake::Waker,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let shell_lua_path =
            shared::shell_lua_path().map_err(|err| format!("failed to resolve shell.lua's path: {err}"))?;
        // One flag per generation (ADR-0044 decision 2), shared by rescue.
        let dirty = DirtyFlag::new();
        // `require` searches here and nowhere else (ADR-0047 decision 1); derive it once.
        let config_dir = shell_lua_path.parent().ok_or("shell.lua's path has no parent directory")?.to_path_buf();
        let loader =
            Loader::new(dirty.clone(), &config_dir).map_err(|err| format!("failed to start the Lua loader: {err}"))?;
        // Capability commands and `process` all use this write path.
        let commands = CommandSender::new(generation_id, outbound_tx);
        let registries = loader
            .register_registries(&commands, lua::RegistryMode::Live(waker))
            .map_err(|err| format!("failed to register the process, palette and file globals: {err}"))?;
        let client = Self::new(loader, shell_lua_path, shaping, commands, registries, dirty)
            .map_err(|err| format!("failed to build the `mantle` namespace: {err}"))?;
        Ok(client)
    }

    /// [`lua::namespace::build`] owns the `mantle` namespace; construction is separate from frame
    /// handling.
    fn new(
        loader: Loader,
        shell_lua_path: PathBuf,
        shaping: ShapingHandle,
        commands: CommandSender,
        registries: lua::Registries,
        dirty: DirtyFlag,
    ) -> mlua::Result<Self> {
        let lua::Registries { process: process_registry, palette, file } = registries;
        let off_thread = OffThread { palette, file };
        // Take it from `commands`, avoiding a drifting clone.
        let namespace = lua::namespace::build(&loader, &dirty, &commands, &shell_lua_path)?;
        Ok(Self {
            shell_lua_path,
            scene: Scene::new(),
            instances: Vec::new(),
            holds_session_lock: false,
            layout_follow_up: false,
            shaping,
            capabilities: namespace.capabilities,
            commands,
            rescue_handle: namespace.rescue,
            screens_handle: namespace.screens,
            screens_payload: namespace.screens_payload,
            request_ids: Default::default(),
            // Matches `lua::namespace::build`'s initial rescue signal.
            rescue_state: (false, String::new()),
            rescue_is_applied_output: false,
            rescue_flips: 0,
            process_registry,
            off_thread,
            idle_registry: namespace.idle,
            dirty,
            last_resolved: None,
            re_resolve_failure: None,
            state: ReloadState { applied_specs: Vec::new(), applied_output: None, pending: None },
            shown_resets: HashMap::new(),
            owes_pass: false,
            loader,
        })
    }

    /// Runs the callbacks of `palette` and `file` calls that finished off the Lua thread.
    pub fn poll_off_thread(&self) {
        self.off_thread.palette.poll();
        self.off_thread.file.poll();
    }

    /// Returns and clears the instance IDs narrowed during the last dirty re-resolve, if any.
    pub fn take_last_resolved(&mut self) -> Option<Vec<String>> {
        self.last_resolved.take()
    }

    /// Writes `rescue`'s `{ is_rescue, error_log }` only when changed. A write marks the shared
    /// `DirtyFlag` (ADR-0044 decision 2); a no-op rewrite could dirty a generation that must not
    /// mutate, unlike the genuine transition rejected by ADR-0044 decision 3. `pub` for
    /// `crate::wayland::App`'s `SessionLockHandler` (ADR-0052 decision 4), used for refused locks
    /// and both `finished` cases, the only user-facing path there.
    pub fn set_rescue_state(&mut self, is_rescue: bool, error_log: &str) {
        self.rescue_is_applied_output = false;
        if self.rescue_state.0 == is_rescue && self.rescue_state.1 == error_log {
            return;
        }
        match lua::namespace::rescue_table(&self.loader, is_rescue, error_log) {
            Ok(table) => {
                let previous = self.rescue_handle.hydrate(mlua::Value::Table(table));
                self.rescue_handle.notify_change(self.loader.lua(), previous);
                self.rescue_state = (is_rescue, error_log.to_string());
            }
            Err(err) => warn!("failed to build rescue state: {err}"),
        }
    }

    /// Before each `shell.lua` evaluation, clear what the last one registered: `process.run` children,
    /// whose `on_exit(nil)` runs first so anything it arms is cleared too, `palette.quantize`
    /// callbacks, timers, `action` exports (ADR-0197) and `on_change` handlers (ADR-0115, ADR-0288),
    /// which are returned. Evaluation registers them afresh; retaining them doubles side effects after
    /// a config save.
    ///
    /// Run again when an evaluation *fails*: `shell.lua` may register several before it raises, and
    /// half a config answering `mantle call` is worse than none. Then the first call's handlers go
    /// back ([`Self::restore_change_handlers`]), as idle thresholds do
    /// ([`crate::lua::idle::IdleRegistry::set_aside`]): a broken save must not turn auto-lock off.
    ///
    /// `first_child` is the first `process.run` id to kill: 0, or for a failed run where its own begin,
    /// since a child the last evaluation's `on_exit` just started is not the failed run's.
    fn clear_registrations(&self, first_child: u64) -> ChangeHandlers {
        self.process_registry.kill_from(first_child);
        self.off_thread.palette.clear();
        self.off_thread.file.clear();
        let handles = self.capabilities.values().chain([&self.rescue_handle, &self.screens_handle]);
        let pushed = handles.map(|handle| (handle.clone(), handle.take_handlers())).collect();
        let states = lua::signal::take_state_handlers(self.loader.lua());
        lua::action::clear(self.loader.lua());
        lua::timer::begin_evaluation(self.loader.lua());
        self.commands.restart_folders_evaluation(true);
        lua::forget_raised();
        ChangeHandlers { pushed, states }
    }

    /// The evaluation failed, so the scene still up keeps its `on_change` handlers (ADR-0441).
    fn restore_change_handlers(&self, kept: ChangeHandlers) {
        for (handle, handlers) in kept.pushed {
            handle.restore_handlers(handlers);
        }
        lua::signal::restore_state_handlers(self.loader.lua(), kept.states);
    }

    /// Evaluates `shell.lua` once at startup. `applied_specs` stays empty only on *evaluation*
    /// failure; a failed *apply* keeps it because surfaces are already bound. Split so the caller expands returned specs via
    /// [`Self::apply_instances`].
    pub fn run_startup_evaluation(&mut self) -> Option<Vec<SurfaceSpec>> {
        self.clear_registrations(0);
        let own = self.commands.next_id();
        self.idle_registry.set_aside();
        match evaluate_and_specs(&self.loader, &self.shell_lua_path, || drop(self.clear_registrations(own))) {
            Ok((output, specs)) => {
                self.state.applied_specs = specs.clone();
                // ADR-0044 decision 2 target: later pushes skip `shell.lua`.
                self.state.applied_output = Some(output);
                lua::timer::promote(self.loader.lua());
                lua::signal::promote_states(self.loader.lua());
                self.commands.promote_folders_evaluation();
                Some(specs)
            }
            Err(err) => {
                error!("startup shell.lua evaluation failed: {err}");
                self.idle_registry.restore_aside();
                self.discard_pending();
                self.set_rescue_state(true, &err.to_string());
                None
            }
        }
    }

    /// Tells the Supervisor where kept screen settings are, once an evaluation is applied.
    pub fn send_outputs_file(&self) {
        lua::outputs_file::send(self.loader.lua(), &self.commands, shared::default_outputs_file());
    }

    /// Replaces `(surface, output)` pairs, from `crate::wayland::run` before first apply and
    /// `OutputHandler` on each hotplug (ADR-0038 decision 3).
    pub fn set_instances(&mut self, instances: Vec<SurfaceInstance>) {
        self.scene.set_order(&instances);
        self.instances = instances;
    }

    /// Arms the per-`Scene::apply` lock-authentication veto (ADR-0052 decision 3) when lock is
    /// requested, not when `locked` arrives; a reload in between could strip the field about to be
    /// shown.
    pub fn set_session_locked(&mut self, locked: bool) {
        self.holds_session_lock = locked;
    }

    /// The set last stored by [`Self::set_instances`], for `crate::wayland::App` to diff without a
    /// second copy that could drift.
    pub fn instances(&self) -> &[SurfaceInstance] {
        &self.instances
    }

    /// Declared surfaces from the applied evaluation, never `shell.lua`. Hotplug expands against
    /// this (ADR-0038 decision 3). Empty before any apply.
    pub fn applied_surface_specs(&self) -> Vec<SurfaceSpec> {
        self.state.applied_specs.clone()
    }

    /// Pushes `screens` (ADR-0041 decision 2) and reports change. As with `set_rescue_state`, the
    /// caller gates a reload on it, so a duplicate must not trigger one.
    pub fn set_screens(&mut self, payload: serde_json::Value) -> bool {
        if self.screens_payload == payload {
            return false;
        }
        match crate::lua::json::to_lua(self.loader.lua(), &payload) {
            Ok(value) => {
                let previous = self.screens_handle.hydrate(value);
                self.screens_handle.notify_change(self.loader.lua(), previous);
                self.screens_payload = payload;
                true
            }
            Err(err) => {
                warn!("failed to convert the screen list to a Lua value: {err}");
                false
            }
        }
    }

    /// Records which of an instance's axes are measured from its own tree rather than allocated to
    /// it, for [`Self::set_instance_size`] to honour, and puts `ceiling` on those axes.
    /// `crate::wayland::layer` pushes both from the *resolved* panel spec, on creation and on every
    /// later pass: the socket parser cannot tell a genuinely omitted extent from a signal-bound
    /// one, since `Bound` defers both to `SizeMode::Content`, and pinning `available` for
    /// a signal-bound extent would strand the surface at its output's size.
    ///
    /// The ceiling is written, not merely permitted, because on a measured axis `available` *is*
    /// the ceiling and nothing else may set it -- `set_instance_size` declines that axis outright.
    /// An axis that becomes measured therefore has to be given one here, or it would keep whatever
    /// the last configure left: a panel reloaded from `width = 200` to a measured width would solve
    /// its content against 200 for the rest of the generation, and no later configure could widen
    /// it. Idempotent, and it dirties only when the ceiling actually moved.
    ///
    /// Unknown ids are ignored, like `set_instance_size`'s.
    pub fn set_measured_axes(&mut self, instance_id: &str, axes: (bool, bool), ceiling: layout::LogicalSize) {
        let Some(instance) = self.instances.iter_mut().find(|i| i.instance_id == instance_id) else {
            return;
        };
        instance.measured_axes = axes;
        let bounded = layout::LogicalSize {
            width: if axes.0 { ceiling.width } else { instance.available.width },
            height: if axes.1 { ceiling.height } else { instance.available.height },
        };
        if instance.available == bounded {
            return;
        }
        instance.available = bounded;
        self.dirty.mark_instance(instance_id);
    }

    /// [`DirtyFlag::marking_from_layout`], for hover rewritten because a node moved under the pointer.
    pub fn marking_from_layout(&self) -> impl Sized + use<> {
        self.dirty.marking_from_layout()
    }

    /// Forces a whole-scene pass, for a surface state change no signal carries.
    pub fn mark_dirty(&self) {
        self.dirty.mark();
    }

    /// Re-applies a newly configured surface's state even when its layout constraints stayed put.
    pub fn mark_instance_dirty(&self, instance_id: &str) {
        self.dirty.mark_instance(instance_id);
    }

    /// Replaces one instance's compositor-configured `available` size and marks that instance
    /// dirty ([`DirtyFlag::mark_instance`], ADR-0023). Ignore unknown ids instead of dirtying a
    /// nonexistent surface.
    ///
    /// A measured axis is left alone (`SurfaceInstance::measured_axes`).
    pub fn set_instance_size(&mut self, instance_id: &str, size: layout::LogicalSize) {
        let Some(instance) = self.instances.iter_mut().find(|i| i.instance_id == instance_id) else {
            return;
        };
        let size = layout::LogicalSize {
            width: if instance.measured_axes.0 { instance.available.width } else { size.width },
            height: if instance.measured_axes.1 { instance.available.height } else { size.height },
        };
        if instance.available == size {
            // Same no-op rule as `set_rescue_state`.
            return;
        }
        instance.available = size;
        self.dirty.mark_instance(instance_id);
    }

    /// Retained scene; `paint_surface` looks up the resolved tree by the `"{id}@{output}"` id in
    /// its `TrackedSurface`.
    pub fn scene(&self) -> &Scene {
        &self.scene
    }

    /// [`Scene::set_field_draft`], marking `instance_id` for the pass that resizes the field.
    pub fn set_field_draft(&mut self, instance_id: &str, id: layout::NodeId, text: &str) -> bool {
        let resized = self.scene.set_field_draft(instance_id, id, text, &self.shaping);
        if resized {
            self.dirty.mark_instance(instance_id);
        }
        resized
    }

    /// [`Scene::set_field_scroll`].
    pub fn set_field_scroll(
        &mut self,
        instance_id: &str,
        id: layout::NodeId,
        scroll: f32,
        top: Option<(usize, f32)>,
    ) -> bool {
        self.scene.set_field_scroll(instance_id, id, scroll, top)
    }

    /// `initial_text` of the fields created since the last call; see [`Scene::take_seeds`].
    pub fn take_seeds(&mut self) -> Vec<(crate::layout::scene::NodeId, String)> {
        self.scene.take_seeds()
    }

    /// This turn's resolve split, for the idle report; see [`Scene::take_resolve_split`].
    pub fn take_resolve_split(&mut self) -> crate::layout::scene::ResolveSplit {
        self.scene.take_resolve_split()
    }

    /// This turn's tick split; see [`Scene::take_tick_split`].
    pub fn take_tick_split(&mut self) -> crate::layout::scene::TickSplit {
        self.scene.take_tick_split()
    }

    /// Relays what a surface's paint actually drew into the retained scene, where a `retain`ing
    /// `image` stops covering the gap and a `transition` starts (ADR-0183), and `image_status`
    /// learns a decode landed or failed. Narrow on purpose: the
    /// scene is not handed out mutably for a caller to walk itself.
    pub fn note_drawn_images(
        &mut self,
        instance_id: &str,
        drawn: &[crate::layout::scene::DrawnImage],
        now: std::time::Instant,
    ) {
        self.scene.note_drawn_images(instance_id, drawn, now);
        self.scene.note_image_loads(instance_id, drawn, self.loader.lua());
        self.mark_layout_readers();
    }

    /// Marks the readers of each layout measurement written since the last take. Written after
    /// this turn's pass, so their pass is owed now rather than at the next unrelated wake.
    fn mark_layout_readers(&mut self) {
        let _layout = self.dirty.marking_from_layout();
        for id in crate::lua::signal::take_layout_changed(self.loader.lua()) {
            self.dirty.mark_cell(id);
            self.owes_pass = true;
        }
    }

    /// Drops a departed instance's retained tree and its `(surface, output)` pair, whenever its
    /// surface is destroyed. Both, because an instance left here reconciles as unchanged, so
    /// nothing rebuilds its surface and the scene re-grows a tree with no `wl_surface` behind it.
    pub fn forget_surface(&mut self, instance_id: &str) {
        crate::lua::signal::forget_instance(self.loader.lua(), instance_id);
        self.scene.forget(instance_id, self.loader.lua());
        self.instances.retain(|instance| instance.instance_id != instance_id);
        self.mark_layout_readers();
    }

    /// Notifications whose action was invoked since the last call, in order.
    pub(crate) fn take_activations(&self) -> Vec<u32> {
        self.commands.take_activations()
    }

    /// This generation's `Lua` builds the `on_click` argument (ADR-0050 decision 3):
    /// `crate::wayland::App` holds the `mlua::Function`, not a VM. Do not hold the borrow across
    /// the call; see [`crate::wayland::App::fire_on_click`].
    pub fn lua(&self) -> &mlua::Lua {
        self.loader.lua()
    }

    #[cfg(test)]
    pub(crate) fn loader(&self) -> &Loader {
        &self.loader
    }

    /// [`crate::lua::collector::work`], after this turn's pass, so a finalizer that wrote a state owes another.
    pub fn collect_garbage(&mut self, slice: std::time::Duration) -> bool {
        let before = lua::signal::write_clock(self.loader.lua());
        let more = lua::collector::work(self.loader.lua(), slice);
        self.owes_pass |= lua::signal::write_clock(self.loader.lua()) != before;
        more
    }

    /// Evaluates `shell.lua` into `pending`, or sets rescue. `true` means there is something to
    /// apply; [`Self::pending_surfaces`] names what it rebuilds (ADR-0216).
    pub fn reevaluate(&mut self) -> bool {
        let kept = self.clear_registrations(0);
        let own = self.commands.next_id();
        self.idle_registry.set_aside();
        match evaluate_and_specs(&self.loader, &self.shell_lua_path, || drop(self.clear_registrations(own))) {
            Ok((output, specs)) => {
                debug!("shell.lua evaluated; applying it");
                self.idle_registry.drop_aside();
                drop(kept);
                self.state.pending = Some((output, specs));
                true
            }
            Err(err) => {
                self.idle_registry.restore_aside();
                self.discard_pending();
                // Before the rescue push, which the kept `mantle.rescue:on_change` hears.
                self.restore_change_handlers(kept);
                error!("shell.lua re-evaluation failed: {err}");
                self.set_rescue_state(true, &err.to_string());
                false
            }
        }
    }

    /// Drops staged side effects of `state.pending` when the caller vetoes applying it, or of a
    /// failed evaluation, after the clear, because that arms the next evaluation.
    pub fn discard_pending(&mut self) {
        self.state.pending = None;
        lua::timer::discard(self.loader.lua());
        self.commands.restart_folders_evaluation(false);
    }

    /// The poll loop's only timeout: when the earliest pending `delay(signal, ms)` is due
    /// (ADR-0146) or the earliest open `pulse(signal, ms)` window closes (ADR-0153). `None` while
    /// nothing is pending, which is the idle case ADR-0124 keeps timeout-free.
    pub fn next_wake_deadline(&self) -> Option<std::time::Instant> {
        let signals = crate::lua::signal::next_wake_deadline(self.loader.lua());
        let timers = crate::lua::timer::next_deadline(self.loader.lua());
        let reset = self.owes_pass.then(std::time::Instant::now);
        // Scheduled apart because only one of them is answered by re-reading the scene: a due
        // signal dirties the tree, a due timer runs config code (ADR-0203).
        signals.into_iter().chain(timers).chain(reset).min()
    }

    /// Runs the config callbacks whose deadline has passed, before this turn's dirty-tree
    /// re-resolve. A `state:set` inside one therefore reaches this turn's pass, which resolves the
    /// *applied* tree.
    pub fn fire_due_timers(&mut self) {
        crate::lua::timer::dispatch_due(self.loader.lua(), std::time::Instant::now());
    }

    /// Writes each `delay` come due and `pulse` window closed, so this turn's re-resolve adopts
    /// the new value in their readers.
    pub fn wake_due_signals(&mut self) {
        let now = crate::lua::timer::now(self.loader.lua());
        for cell in crate::lua::signal::take_due_wake(self.loader.lua(), now) {
            self.dirty.mark_cell(cell);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::layout::instance::{OutputGeometry, expand_instances};
    use crate::lua::capability::tests::queued_command;
    use crate::lua::surfaces::surface_specs;
    use crate::lua::tests::probe;
    use shared::{ProcessExited, ProcessOutputLine, StateSnapshot, SupervisorFrame};

    /// Reads `rescue:get()` by probe script; `CapabilityHandle` has no getter, so this is the
    /// only way to observe `set_rescue_state`'s stored value.
    pub(super) fn rescue_state(loader: &Loader) -> (bool, String) {
        let setup = "is_rescue, error_log = mantle.rescue:get().is_rescue, mantle.rescue:get().error_log";
        (probe(loader, setup, "is_rescue"), probe(loader, setup, "error_log"))
    }

    /// Pushes `payload` for `capability`.
    pub(crate) fn push(client: &RendererClient, capability: &str, revision: u32, payload: serde_json::Value) {
        let snapshot = StateSnapshot { capability: capability.to_string(), revision, payload };
        client.apply_state_snapshot(snapshot).unwrap();
    }

    /// Client with a real outbound channel; return its receiver for queued socket frames.
    fn test_client(shell_lua_path: &std::path::Path) -> (RendererClient, mpsc::UnboundedReceiver<RendererFrame>) {
        let (outbound_tx, outbound_rx) = mpsc::unbounded_channel();
        let dirty = DirtyFlag::new();
        let loader = Loader::new(dirty.clone(), shell_lua_path.parent().unwrap()).unwrap();
        let commands = CommandSender::new(0, outbound_tx);
        let registries = loader.register_registries(&commands, lua::RegistryMode::Check).unwrap();
        let client = RendererClient::new(
            loader,
            shell_lua_path.to_path_buf(),
            ShapingHandle::spawn(),
            commands,
            registries,
            dirty,
        )
        .unwrap();
        (client, outbound_rx)
    }

    /// A client over a fresh `shell.lua` holding `source`; the dir must outlive the test.
    pub(crate) fn client_for(
        source: &str,
    ) -> (tempfile::TempDir, std::path::PathBuf, RendererClient, mpsc::UnboundedReceiver<RendererFrame>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shell.lua");
        std::fs::write(&path, source).unwrap();
        let (client, outbound_rx) = test_client(&path);
        (dir, path, client, outbound_rx)
    }

    /// A client over a config path that does not exist, for tests that push state or run Lua directly.
    pub(crate) fn bare_client() -> (RendererClient, mpsc::UnboundedReceiver<RendererFrame>) {
        test_client(std::path::Path::new("/no/such/shell.lua"))
    }

    /// One 1920x1080 `"TEST"` output keeps fixture ids readable (`"bar@TEST"`).
    fn test_outputs() -> Vec<OutputGeometry> {
        vec![OutputGeometry { name: "TEST".to_string(), size: layout::LogicalSize { width: 1920.0, height: 1080.0 } }]
    }

    /// `crate::wayland::run` startup order: evaluate, expand, store instances, apply.
    pub(crate) fn run_startup(client: &mut RendererClient) -> bool {
        let Some(specs) = client.run_startup_evaluation() else {
            return false;
        };
        let instances = expand_instances(&specs, &test_outputs());
        client.set_instances(instances);
        client.apply_instances()
    }

    /// Reloads `path` with `source` the way `App::apply_pending` does, keeping the one output.
    pub(super) fn reload(client: &mut RendererClient, path: &std::path::Path, source: &str) -> bool {
        std::fs::write(path, source).unwrap();
        if !client.reevaluate() {
            return false;
        }
        let (specs, _) = client.pending_surfaces().unwrap();
        client.set_instances(expand_instances(&specs, &test_outputs()));
        client.handle_apply_pending()
    }

    /// Instances for exactly `ids`, for tests that seed `state.pending` instead of [`run_startup`].
    pub(super) fn instances_for(ids: &[&str]) -> Vec<SurfaceInstance> {
        ids.iter()
            .map(|id| SurfaceInstance {
                instance_id: format!("{id}@TEST"),
                declared_id: (*id).to_string(),
                output: "TEST".to_string(),
                available: layout::LogicalSize { width: 1920.0, height: 1080.0 },
                measured_axes: (false, false),
            })
            .collect()
    }

    /// All queued capability starts that `queued_command` skips.
    pub(super) fn queued_starts(outbound_rx: &mut mpsc::UnboundedReceiver<RendererFrame>) -> Vec<String> {
        let mut started = Vec::new();
        while let Ok(frame) = outbound_rx.try_recv() {
            if let RendererFrame::StartCapability { capability } = frame {
                started.push(capability.to_string());
            }
        }
        started
    }

    /// ADR-0070 decision 1: reading starts it, an evaluation touching no capability costs nothing, and
    /// `__index` fires once per name because it moves the member onto the table (a `computed` in a
    /// `list` `each` reads `mantle.audio` once per row per layout pass; starting per read would be
    /// a frame per row per frame). A typo stays ordinary nil so the config line gets named; any other
    /// metamethod result would make `mantle.audioo:get()` fail inside the engine.
    #[test]
    fn capability_reads_start_only_rostered_names_once() {
        for (script, expected, case) in [
            ("local _ = mantle.audio", vec!["audio"], "a read starts it"),
            ("local _ = mantle.version.major", vec![], "`version` is off the roster and has nothing behind it"),
            ("for _ = 1, 50 do local _ = mantle.audio end", vec!["audio"], "a re-read queues no second start"),
            ("assert(mantle.audioo == nil)", vec![], "a name no capability owns reads nil and starts nothing"),
            ("computed({ mantle.idle }, function() end)", vec!["idle"], "binding a wrapped capability starts it"),
        ] {
            let (client, mut outbound_rx) = bare_client();
            client.loader.lua().load(script).exec().unwrap();
            assert_eq!(queued_starts(&mut outbound_rx), expected, "{case}");
        }
    }

    /// The Supervisor drops a command for a capability it has not started.
    #[test]
    fn mantle_idle_starts_ahead_of_its_first_command() {
        let (client, mut outbound_rx) = bare_client();
        client.loader.lua().load(r#"mantle.idle:inhibit("video")"#).exec().unwrap();
        let first = outbound_rx.try_recv().unwrap();
        assert!(
            matches!(first, RendererFrame::StartCapability { capability: shared::Capability::Idle }),
            "got {first:?}"
        );
        assert!(matches!(outbound_rx.try_recv(), Ok(RendererFrame::Command(_))));
    }

    /// A computed asking for `hover("b")` in its body, in a surface that does not re-resolve, holds only
    /// a reader edge on the cell: sweeping the name would give the re-added node a cell it never reads.
    #[test]
    fn a_computed_reading_a_hover_by_name_follows_its_node_removed_and_re_added() {
        let (_dir, _, mut client, _outbound_rx) = client_for(
            r#"
            local tip = computed({ state("k", 0) }, function() return hover("b"):get() end)
            return {
                panel { id = "tip", layer = "top", child = rect { width = 10, height = 10, visible = tip } },
                panel { id = "bar", layer = "top", child = row { width = 50, height = state("n", 10),
                    children = state("shown", true):map(function(shown)
                        return shown and { rect { width = 50, height = 20, hover = hover("b") } } or {}
                    end) } },
            }
            "#,
        );
        assert!(run_startup(&mut client));
        let lua = client.loader.lua().clone();
        let run = |client: &mut RendererClient, src: &str| {
            lua.load(src).exec().unwrap();
            while client.re_resolve_if_dirty() {}
        };
        run(&mut client, r#"state("shown", true):set(false)"#);
        lua.gc_collect().unwrap();
        run(&mut client, r#"state("n", 10):set(11)"#);
        run(&mut client, r#"state("shown", true):set(true)"#);
        let hovered = lua.load(r#"return hover("b")"#).eval::<mlua::AnyUserData>().unwrap();
        let handle = crate::lua::signal::from_userdata(&hovered).unwrap().hover_handle().unwrap();
        handle.set_changed(mlua::Value::Boolean(true));
        while client.re_resolve_if_dirty() {}
        let tip = &client.scene.surface("tip@TEST").unwrap().children[0];
        assert!(tip.visible, "the computed still reads the cell the re-added node writes");
    }

    /// Absolute centres of `hover` nodes, accumulating parent-relative origins as `layout::hit`
    /// does.
    fn hover_region_centres(
        node: &crate::layout::ResolvedNode,
        x: f32,
        y: f32,
        out: &mut Vec<crate::geometry::LogicalPoint>,
    ) {
        let (x, y) = (x + node.rect.x, y + node.rect.y);
        // A zero-size node has no centre anything can point at.
        if node.properties.contains_key("hover") && node.rect.width > 0.0 && node.rect.height > 0.0 {
            out.push(crate::geometry::LogicalPoint { x: x + node.rect.width / 2.0, y: y + node.rect.height / 2.0 });
        }
        for child in &node.children {
            hover_region_centres(child, x, y, out);
        }
    }

    #[test]
    fn a_popup_bound_to_a_hover_slot_opens_for_that_slot_alone_and_closes_when_the_pointer_leaves() {
        // The other half of ADR-0062: `hover(name)` -> pill `hover`, `hover_rect(name)` ->
        // popup `anchor_rect`, and the popup's `visible`.
        //
        // Two slots, because the contract is that a point inside one region is outside the other:
        // one region alone could not tell "opens when hovered" from "always open".
        let (_dir, _path, mut client, _outbound_rx) = client_for(
            r##"
            local left, right = hover("left"), hover("right")
            return {
                panel {
                    id = "bar", layer = "top", width = "fill", height = 40,
                    child = row {
                        width = "fill", height = "fill", spacing = 0,
                        children = {
                            row { id = "left_pill", width = 60, height = 20, hover = left },
                            row { id = "right_pill", width = 60, height = 20, hover = right },
                        },
                    },
                },
                popup {
                    id = "tip", parent = "bar",
                    anchor_rect = hover_rect("left"),
                    visible = left,
                    width = 120, height = 40,
                    grab = false,
                    anchor = "bottom_left", gravity = "bottom_right",
                    child = rect { width = 120, height = 40, background = "#000000ff" },
                },
            }
            "##,
        );
        assert!(run_startup(&mut client), "the fixture must resolve into a scene");

        let tip_is_up = |client: &RendererClient| client.scene.surface("tip").expect("the popup resolves").visible;
        assert!(!tip_is_up(&client), "a hover popup is not up before the pointer has been anywhere");

        // Cloned: the loop re-resolves through `client`, and the centres are the bar as it stood
        // before any of that.
        let bar = client.scene.surface("bar@TEST").unwrap().clone();
        let mut centres = Vec::new();
        hover_region_centres(&bar, 0.0, 0.0, &mut centres);
        assert_eq!(centres.len(), 2, "the fixture declares one hover region per pill");

        let mut opened_by = 0;
        for centre in centres {
            let writes = layout::hover::hover_writes_at(&bar, Some(centre));
            // Applied as `App::sync_hover` does: a point inside one region is outside the others,
            // and turning those *off* is half the walk.
            for write in &writes {
                assert_eq!(
                    write.hovered,
                    write.rect.is_some_and(|rect| rect.contains(centre)),
                    "a region lights exactly when it contains the point"
                );
            }
            for write in writes {
                write.signal.hover_handle().unwrap().set_changed(mlua::Value::Boolean(write.hovered));
                let Some(rect) = write.rect else {
                    continue;
                };
                // The popup's `anchor_rect`; a wrong shape fails the re-resolve below.
                let table = crate::lua::marshal::rect_table(client.lua(), rect).unwrap();
                write.signal.hover_rect_handle().unwrap().set_changed(mlua::Value::Table(table));
            }
            client.re_resolve_if_dirty();
            if tip_is_up(&client) {
                opened_by += 1;
            }
        }
        assert_eq!(opened_by, 1, "the slot the popup names opens it, and the other one does not");

        // Closing again. `anchor_rect` keeps its last rect rather than clearing, which is what
        // preserves the non-zero rule on the way out.
        let bar = client.scene.surface("bar@TEST").unwrap();
        for write in layout::hover::hover_writes_at(bar, None) {
            write.signal.hover_handle().unwrap().set_changed(mlua::Value::Boolean(false));
        }
        assert!(client.re_resolve_if_dirty());
        assert!(!tip_is_up(&client), "the pointer left the bar, so the popup closed");
    }

    #[test]
    fn a_surface_whose_visible_reads_a_capability_goes_up_and_down_with_the_payload() {
        let (_dir, _, mut client, _outbound_rx) = client_for(
            r##"
            return { panel {
                id = "notification_area", layer = "top", anchor = { top = true, right = true },
                width = 200, height = 60,
                -- `false` until the first push, as at real boot (nil would leave `visible` at its default, true).
                visible = mantle.notifications:map(function(n) return #n.feed > 0 end, false),
                child = rect { width = 200, height = 60, background = "#111111ff" },
            } }
            "##,
        );
        assert!(run_startup(&mut client), "the fixture must resolve into a scene");

        let card_is_up = |client: &RendererClient| {
            client.scene.surface("notification_area@TEST").expect("the card resolves").visible
        };
        assert!(!card_is_up(&client), "nothing has been received, so there is nothing to show");

        push(
            &client,
            "notifications",
            1,
            serde_json::json!({ "feed": [{ "id": 7, "app_name": "Zen", "summary": "a thing happened" }] }),
        );
        assert!(client.re_resolve_if_dirty());
        assert!(card_is_up(&client), "a notification in the feed puts the card up");

        // The Supervisor expires it from the feed (ADR-0033); auto-hide is only this empty list,
        // with no timer here.
        push(&client, "notifications", 2, serde_json::json!({ "feed": [] }));
        assert!(client.re_resolve_if_dirty());
        assert!(!card_is_up(&client), "an expired feed takes the card with it");
    }

    #[test]
    fn every_rostered_capability_rescue_and_screens_are_on_the_mantle_table_and_read_nil_or_empty_at_boot() {
        // ADR-0037: every rostered capability is `mantle.<name>`, a live signal reading nil at
        // boot, never an index-into-nil rescue error.
        let (client, _outbound_rx) = bare_client();

        for capability in shared::Capability::ALL.iter().map(|c| c.as_str()) {
            let setup = format!("is_nil = mantle.{capability}:get() == nil");
            assert!(
                probe::<bool>(&client.loader, &setup, "is_nil"),
                "mantle.{capability} should read nil before its first snapshot"
            );
        }

        // `rescue` and `screens` both live under `mantle.*`, like capabilities.
        let setup = r#"
            rescued = mantle.rescue:get().is_rescue
            screen_count = #mantle.screens:get()
        "#;
        assert!(!probe::<bool>(&client.loader, setup, "rescued"));
        assert_eq!(probe::<i64>(&client.loader, setup, "screen_count"), 0);
    }

    /// `RendererClient::new` seeds after `Loader::new` registers the root-role constructors. A
    /// bare `lock` seed would silently overwrite the constructor; `set` over an existing global
    /// is silent, so `lock { ... }` would report "attempt to call a userdata value" against the
    /// config rather than the seed. Assert after a full generation, because that registration
    /// order is the contract.
    #[test]
    fn a_full_generation_keeps_lock_as_the_node_constructor_and_puts_the_capability_on_mantle() {
        let (_dir, _, mut client, _outbound_rx) = client_for(
            r##"return {
                panel { id = "bar", layer = "top" },
                lock {
                    id = "screen",
                    child = text { content = mantle.lock:map(function(s) return (s and s.error) or "" end) },
                },
            }"##,
        );
        push(
            &client,
            "lock",
            1,
            serde_json::json!({ "active": false, "authenticating": false, "attempts": 2, "error": "authentication failed" }),
        );

        assert!(run_startup(&mut client), "a config declaring a lock screen must build a scene");

        let setup = r#"
            lock_kind = lock { id = "screen" }.kind
            capability_type = type(mantle.lock)
            attempts = mantle.lock:get().attempts
        "#;
        assert_eq!(
            probe::<String>(&client.loader, setup, "lock_kind"),
            "lock",
            "the global `lock` must still be the node constructor"
        );
        assert_eq!(probe::<String>(&client.loader, setup, "capability_type"), "userdata");
        assert_eq!(
            probe::<i64>(&client.loader, setup, "attempts"),
            2,
            "the `lock` StateSnapshot must reach `mantle.lock`, not a bare global nothing registered"
        );
    }

    #[test]
    fn a_destroyed_surface_leaves_the_reconcile_set_with_its_tree() {
        let (_dir, _, mut client, _outbound_rx) = client_for(r#"return panel { id = "bar", layer = "top" }"#);
        client.set_instances(instances_for(&["bar", "menu"]));

        client.forget_surface("bar@TEST");

        assert_eq!(
            client.instances().iter().map(|instance| instance.instance_id.as_str()).collect::<Vec<_>>(),
            ["menu@TEST"]
        );
    }

    /// Lock screen whose `child` holds the `secure_submit` field.
    fn lock_config(background: &str) -> String {
        format!(
            r##"return {{
                panel {{ id = "bar", layer = "top" }},
                lock {{ id = "screen", child = column {{ background = "{background}", children = {{
                    textfield {{ mask_character = "*", secure_submit = {{ capability = "lock", action = "authenticate" }} }},
                }} }} }},
            }}"##
        )
    }

    #[test]
    fn an_in_place_reload_may_restyle_a_live_lock_screen() {
        // A lock's fingerprint is only its `id`, so edits inside the lock rebuild nothing. Restyles must
        // land (ADR-0052 decision 2); the veto on removing the way out is the test below.
        let (_dir, path, mut client, _outbound_rx) = client_for(&lock_config("#101010FF"));
        assert!(run_startup(&mut client));
        client.set_session_locked(true);

        // Restyle: same surfaces and field, different colour.
        assert!(reload(&mut client, &path, &lock_config("#204080FF")));
        let restyled = client.scene.surface("screen@TEST").expect("the lock instance is still resolved");
        assert_eq!(
            restyled.children[0].properties.get("background").unwrap().as_string().unwrap().to_string_lossy(),
            "#204080FF",
            "restyling a live lock screen is the reason it is painted from Lua at all"
        );
    }

    #[test]
    fn the_lock_veto_follows_the_outputs_rather_than_the_instances_it_was_armed_with() {
        // This apply mirrors `handle_output_change`: re-expand applied specs against current
        // outputs, store, resolve.
        let (_dir, path, mut client, _outbound_rx) = client_for(&lock_config("#101010FF"));
        assert!(run_startup(&mut client));
        client.set_session_locked(true);

        let specs = client.applied_surface_specs();
        let docked = vec![OutputGeometry {
            name: "DP-1".to_string(),
            size: layout::LogicalSize { width: 2560.0, height: 1440.0 },
        }];
        client.set_instances(expand_instances(&specs, &docked));
        assert!(client.apply_instances(), "the freshly plugged output resolves its own lock surface");

        std::fs::write(
            &path,
            r##"return {
            panel { id = "bar", layer = "top" },
            lock { id = "screen", child = column { background = "#101010FF", children = {} } },
        }"##,
        )
        .unwrap();
        assert!(client.reevaluate());
        client.handle_apply_pending();

        let live =
            client.scene.surface("screen@DP-1").expect("the lock instance on the output that is actually plugged in");
        assert_eq!(
            live.children[0].children.len(),
            1,
            "the veto must ask what is on the glass now, not what was there when the lock was taken"
        );
        assert_eq!(live.children[0].children[0].kind, "textfield", "a refused apply rolls the scene back");
    }

    #[test]
    fn a_second_lock_declaration_is_refused_at_evaluation() {
        // Both entry points refuse it: startup and `Reevaluate`.
        let two_locks = r#"return { lock { id = "first" }, lock { id = "second" } }"#;
        let (_dir, _, mut client, _outbound_rx) = client_for(two_locks);

        assert!(!run_startup(&mut client), "a config with two `lock` surfaces must not produce a generation");
        let (is_rescue, error_log) = rescue_state(&client.loader);
        assert!(is_rescue, "the refusal has to be visible somewhere, and rescue is where an evaluation failure goes");
        assert!(error_log.contains("`lock` surfaces"), "the message must name what was refused: {error_log}");

        assert!(!client.reevaluate(), "a second lock must fail the reevaluation rather than be staged");
        assert!(client.state.pending.is_none());
    }

    #[test]
    fn a_failed_startup_evaluation_drops_the_idle_thresholds_it_registered() {
        let (_dir, _, mut client, _outbound_rx) = client_for(
            r#"mantle.idle:register_threshold(30, function() ran = true end, function() end)
            error("after the threshold")"#,
        );
        assert!(client.run_startup_evaluation().is_none());
        client.idle_registry.dispatch_event(30, shared::IdleState::Idled);
        let ran = client.lua().globals().get::<Option<bool>>("ran").unwrap();
        assert_eq!(ran, None, "a rejected config's on_idle ran");
    }

    #[test]
    fn only_an_evaluation_that_succeeds_replaces_the_idle_thresholds() {
        let config = |tag: &str, rest: &str| {
            format!(
                r#"events = events or {{}}
                local function note(what) return function() events[#events + 1] = "{tag} " .. what end end
                mantle.idle:register_threshold(30, note("idle"), note("resume"))
                {rest}
                return panel {{ id = "bar", layer = "top" }}"#
            )
        };
        let (_dir, path, mut client, mut outbound_rx) = client_for(&config("old", ""));
        assert!(run_startup(&mut client));
        let mut actions = || -> Vec<String> {
            std::iter::from_fn(|| queued_command(&mut outbound_rx)).map(|envelope| envelope.params.action).collect()
        };
        assert_eq!(actions(), ["register"]);
        let dispatch = |client: &RendererClient, state| {
            client.idle_registry.dispatch_event(30, state);
            client.lua().load("local all = table.concat(events, ',') events = {} return all").eval::<String>().unwrap()
        };
        let resumed = shared::IdleState::Resumed { cause: shared::ResumeCause::Input };
        assert_eq!(dispatch(&client, shared::IdleState::Idled), "old idle");

        std::fs::write(&path, config("broken", "error('after the threshold')")).unwrap();
        assert!(!client.reevaluate());
        assert_eq!(actions(), ["forget_thresholds", "register", "forget_thresholds", "register"]);
        // Idle already, so a registration made now runs at once: `idled` came back as well.
        client
            .lua()
            .load("mantle.idle:register_threshold(30, function() late = true end, function() end)")
            .exec()
            .unwrap();
        assert!(client.lua().globals().get::<Option<bool>>("late").unwrap().is_some());
        assert_eq!(actions(), ["register"]);
        assert_eq!(dispatch(&client, resumed), "old resume", "a dimmed screen comes back after a failed save");

        std::fs::remove_file(&path).unwrap();
        assert!(!client.reevaluate());
        assert_eq!(actions(), ["forget_thresholds", "register"]);
        assert_eq!(dispatch(&client, shared::IdleState::Idled), "old idle", "an unreadable file keeps them too");

        assert!(reload(&mut client, &path, &config("new", "")));
        assert_eq!(actions(), ["forget_thresholds", "register"]);
        assert_eq!(dispatch(&client, resumed), "new resume", "a good save drops the old ones");
    }

    /// Which declarations a reevaluation rebuilds, from what was last applied. `xdg-shell.xml`
    /// permits `set_title`/`set_app_id` after mapping, so a title edit must not respawn the process.
    /// ADR-0038 decision 2: layer-shell accepts `margin`, exclusive zone, `keyboard_interactivity`
    /// and size on a live surface; comparing whole specs would remap a bar just to move it 4px.
    /// `get_layer_surface` fixes the namespace at creation, so that edit needs a new layer surface.
    #[test]
    fn reevaluate_names_the_declarations_to_rebuild() {
        for (applied, edited, rebuilt, case) in [
            (
                r#"return window { id = "settings", title = "Settings" }"#,
                r#"return window { id = "settings", title = "Mantle settings", app_id = "mantle.settings" }"#,
                vec![],
                "a window's title is an in-place field",
            ),
            (
                r#"return panel { id = "bar", layer = "top", margin = { left = 4 }, keyboard_interactivity = "none", exclusive_zone = false, height = 32 }"#,
                r#"return panel { id = "bar", layer = "top", margin = { left = 40 }, keyboard_interactivity = "exclusive", exclusive_zone = true, height = 48 }"#,
                vec![],
                "margin, keyboard_interactivity, exclusive_zone and size are in-place fields",
            ),
            (
                r#"return panel { id = "bar", layer = "top" }"#,
                r#"return panel { id = "bar", layer = "top", namespace = "my-bar" }"#,
                vec!["bar"],
                "the namespace rebuilds that panel",
            ),
            (
                r#"return panel { id = "other", layer = "top" }"#,
                r#"return panel { id = "bar", layer = "top" }"#,
                vec!["bar"],
                "`bar` is new; `other` goes because no fresh instance names it",
            ),
        ] {
            let (_dir, path, mut client, _outbound_rx) = client_for(applied);
            client.state.applied_specs = surface_specs(&client.loader.evaluate_file(&path).unwrap()).unwrap();

            std::fs::write(&path, edited).unwrap();
            assert!(client.reevaluate(), "{case}");
            let (specs, names) = client.pending_surfaces().expect("staged");
            assert_eq!(specs.len(), 1, "{case}");
            assert_eq!(names, rebuilt, "{case}");
        }
    }

    /// `anchor_rect` feeds `xdg_positioner::set_anchor_rect`; zero size leaves it incomplete, so
    /// `get_popup` raises `invalid_positioner` and kills Wayland. Likewise `set_max_size` raises
    /// `invalid_size` when max < min. A config typo must instead be an evaluation `LayoutError` in
    /// `rescue.error_log`, naming the property.
    #[test]
    fn a_malformed_surface_fails_the_evaluation_and_names_the_property_in_rescue() {
        for (src, property) in [
            (
                r#"return {
                panel { id = "bar", layer = "top" },
                popup { id = "menu", parent = "bar", width = 200, height = 120,
                        anchor_rect = { x = 0, y = 0, width = 0, height = 0 } },
            }"#,
                "anchor_rect",
            ),
            (
                r#"return window { id = "settings", min_size = { width = 800, height = 600 }, max_size = { width = 320, height = 240 } }"#,
                "max_size",
            ),
        ] {
            let (_dir, _, mut client, _outbound_rx) = client_for(src);

            assert!(client.run_startup_evaluation().is_none(), "{property}: the whole evaluation must fail");

            let (is_rescue, error_log) = rescue_state(&client.loader);
            assert!(is_rescue, "{property}");
            assert!(error_log.contains(property), "rescue's error_log needs {property} named: {error_log}");
        }
    }

    #[test]
    fn a_successful_reevaluate_after_a_startup_failure_creates_every_surface() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("shell.lua");
        let (mut client, _outbound_rx) = test_client(&missing);
        run_startup(&mut client);
        assert!(client.state.applied_specs.is_empty(), "startup must have failed (no file yet)");

        std::fs::write(&missing, r#"return panel { id = "bar", layer = "top" }"#).unwrap();
        assert!(client.reevaluate(), "the first successful evaluation after a startup failure must be applied");
        assert_eq!(
            client.pending_surfaces().map(|(_, rebuilt)| rebuilt),
            Some(vec!["bar".to_string()]),
            "nothing was applied, so every declaration gets its surfaces"
        );
    }

    #[test]
    fn a_removed_declaration_applies_in_place_once_its_instance_is_gone_too() {
        let (_dir, path, mut client, _outbound_rx) =
            client_for(r#"return { panel { id = "bar", layer = "top" }, panel { id = "dock", layer = "top" } }"#);
        assert!(run_startup(&mut client));

        std::fs::write(&path, r#"return { panel { id = "bar", layer = "top" } }"#).unwrap();
        assert!(client.reevaluate());
        let (_, rebuilt) = client.pending_surfaces().expect("staged");
        assert!(rebuilt.is_empty(), "removing `dock` rebuilds nothing; reconcile drops its instance");

        // What `App::apply_pending` does: the scene resolves against the fresh instance set.
        client.set_instances(instances_for(&["bar"]));
        assert!(client.handle_apply_pending());
        assert!(client.scene.surface("bar@TEST").is_some());
    }

    /// A started client whose one `bar` fills the output.
    fn started_fill_bar() -> (tempfile::TempDir, RendererClient, mpsc::UnboundedReceiver<RendererFrame>) {
        let (dir, _, mut client, outbound_rx) =
            client_for(r#"return panel { id = "bar", layer = "top", width = "fill", height = "fill" }"#);
        assert!(run_startup(&mut client), "startup must have applied");
        (dir, client, outbound_rx)
    }

    #[test]
    fn a_measured_axis_keeps_its_ceiling_when_the_compositor_configures_the_size_it_asked_for() {
        // Why the granted size must not come back as the ceiling: `SurfaceInstance::measured_axes`.
        let (_dir, mut client, _outbound_rx) = started_fill_bar();

        let ceiling = client.instances.iter().find(|i| i.instance_id == "bar@TEST").unwrap().available;
        client.set_measured_axes("bar@TEST", (true, false), ceiling);
        client.dirty.take();

        client.set_instance_size("bar@TEST", layout::LogicalSize { width: 342.0, height: 32.0 });

        let after = client.instances.iter().find(|i| i.instance_id == "bar@TEST").unwrap().available;
        assert_eq!(after.width, ceiling.width, "the measured axis keeps the ceiling it was seeded with");
        assert_eq!(after.height, 32.0, "the allocated axis takes the configured size, as before");
    }

    #[test]
    fn an_axis_that_becomes_measured_is_given_a_ceiling_instead_of_keeping_its_last_allocation() {
        let (_dir, mut client, _outbound_rx) = started_fill_bar();
        client.set_instance_size("bar@TEST", layout::LogicalSize { width: 200.0, height: 39.0 });
        client.dirty.take();

        let ceiling = layout::LogicalSize { width: 1920.0, height: 1080.0 };
        client.set_measured_axes("bar@TEST", (true, false), ceiling);

        let instance = client.instances.iter().find(|i| i.instance_id == "bar@TEST").unwrap();
        assert_eq!(instance.measured_axes, (true, false));
        assert_eq!(instance.available.width, 1920.0, "the newly measured axis takes the ceiling it may grow into");
        assert_eq!(instance.available.height, 39.0, "the allocated axis keeps what the compositor configured");
        assert!(client.dirty.take(), "the tree must be solved again against the room it actually has");
    }

    #[test]
    fn recording_the_same_measurement_again_changes_nothing_and_names_no_instance_it_lacks() {
        // It runs on every resolved pass, so a pass that re-derived the same panel spec must not
        // cost a re-resolve of every surface in the scene.
        let (_dir, mut client, _outbound_rx) = started_fill_bar();
        assert!(!client.dirty.take(), "a clean startup leaves the flag clear");
        let ceiling = client.instances.iter().find(|i| i.instance_id == "bar@TEST").unwrap().available;

        client.set_measured_axes("bar@TEST", (false, true), ceiling);
        assert!(!client.dirty.take(), "the ceiling it already had is not a change to any tree");

        client.set_measured_axes("no-such-surface@TEST", (true, true), ceiling);
        assert!(!client.dirty.take(), "an unknown id is ignored, the way an unknown configure is");
    }

    #[test]
    fn set_instance_size_replaces_one_instances_available_size_and_marks_the_scene_dirty() {
        // `configure` reuses ADR-0044 decision 2's one dirty flag, not a second change mechanism.
        let (_dir, mut client, _outbound_rx) = started_fill_bar();
        assert!(!client.dirty.take(), "a clean startup leaves the flag clear");
        assert_eq!(
            client.scene.surface("bar@TEST").unwrap().rect.height,
            1080.0,
            "the first resolve uses the output's own size"
        );

        client.set_instance_size("bar@TEST", layout::LogicalSize { width: 1920.0, height: 32.0 });

        assert!(client.re_resolve_if_dirty(), "a new configured size must mark the scene dirty and re-resolve");
        assert_eq!(
            client.scene.surface("bar@TEST").unwrap().rect.height,
            32.0,
            "the surface must now resolve against the size the compositor actually configured, not the whole output"
        );
    }

    #[test]
    fn one_surface_on_two_outputs_resolves_two_trees_against_two_different_sizes() {
        // `output = "all"` across laptop and 4K external means two configured sizes; one declared
        // surface tree cannot serve both.
        let (_dir, _, mut client, _outbound_rx) =
            client_for(r#"return panel { id = "bar", layer = "top", width = "fill", height = "fill" }"#);

        let specs = client.run_startup_evaluation().expect("the fixture evaluates");
        let outputs = vec![
            OutputGeometry { name: "eDP-1".to_string(), size: layout::LogicalSize { width: 1920.0, height: 1080.0 } },
            OutputGeometry { name: "DP-1".to_string(), size: layout::LogicalSize { width: 3840.0, height: 2160.0 } },
        ];
        client.set_instances(expand_instances(&specs, &outputs));
        assert!(client.apply_instances());

        assert_eq!(client.scene.surface("bar@eDP-1").unwrap().rect.width, 1920.0);
        assert_eq!(client.scene.surface("bar@DP-1").unwrap().rect.width, 3840.0);
        assert!(client.scene.surface("bar").is_none(), "the declared id alone is not a key any more");
    }

    #[test]
    fn a_panel_naming_an_unplugged_monitor_gets_no_instance_and_no_resolved_tree() {
        let (_dir, _, mut client, _outbound_rx) =
            client_for(r#"return panel { id = "bar", layer = "top", output = "HDMI-A-9" }"#);

        assert!(
            run_startup(&mut client),
            "an unmatched monitor is not an apply failure -- there is simply nothing to resolve"
        );
        assert!(client.scene.surface("bar@TEST").is_none());
        assert!(client.instances.is_empty());
    }

    /// `screens_payload` shape, hand-written so tests need no live compositor via `crate::wayland`.
    fn screens_json(names: &[&str]) -> serde_json::Value {
        serde_json::Value::Array(
            names
                .iter()
                .map(|name| serde_json::json!({ "name": name, "width": 1920, "height": 1080, "scale": 1, "refresh": 60.0 }))
                .collect(),
        )
    }

    #[test]
    fn a_config_looping_over_screens_declares_one_panel_per_connected_output() {
        // ADR-0041 decision 1: no `variants`; Lua already has `for`. Without the pre-evaluation
        // seed, this loop would run zero times.
        let (_dir, _, mut client, _outbound_rx) = client_for(
            r#"
            local panels = {}
            for _, screen in ipairs(mantle.screens:get()) do
                panels[#panels + 1] = panel { id = "bar@" .. screen.name, layer = "top", output = screen.name }
            end
            return panels
            "#,
        );

        assert!(client.set_screens(screens_json(&["eDP-1", "DP-1"])));
        let specs = client.run_startup_evaluation().expect("the config must evaluate");

        assert_eq!(specs.iter().map(SurfaceSpec::declared_id).collect::<Vec<_>>(), ["bar@eDP-1", "bar@DP-1"]);
        assert!(matches!(&specs[1], SurfaceSpec::Panel(panel) if panel.topology.output == "DP-1"));
    }

    #[test]
    fn set_screens_repeating_the_same_list_reports_no_change_and_leaves_the_scene_clean() {
        // `update_output` handles changes absent from `screens`; an unchanged push buys neither
        // `Scene::apply` nor a re-evaluation.
        let (_dir, _, mut client, _outbound_rx) = client_for(r#"return panel { id = "bar", layer = "top" }"#);
        client.set_screens(screens_json(&["eDP-1"]));
        run_startup(&mut client);

        assert!(!client.set_screens(screens_json(&["eDP-1"])), "the same list is not an output change");
        assert!(!client.dirty.take(), "and must not mark the scene dirty");
    }

    /// ADR-0288: a `mantle set` runs the state's handler before the pass that paints it. ADR-0441: only
    /// an evaluation that succeeds replaces the handlers, and a failed one is no change of its own.
    #[test]
    fn on_change_runs_before_the_pass_and_only_an_evaluation_that_succeeds_replaces_it() {
        let config = |tag: &str, rest: &str| {
            format!(
                r#"heard, held = heard or {{}}, held or {{}}
                local function note(what) return function() heard[#heard + 1] = "{tag} " .. what end end
                local open = state("open", false)
                local hint = state("hint", "idle")
                open:on_change(function(now) hint:set(now and "open" or "closed") end)
                open:on_change(note("state"))
                open:map(function() return held end):on_change(note("map"))
                require("part")
                mode = "{tag}"
                mantle.clock:on_change(function() note("clock " .. mode .. tostring(extra) .. require("part"))() end)
                mantle.rescue:on_change(note("rescue"))
                {rest}
                return panel {{ id = "bar", layer = "top", child = text {{ content = hint }} }}"#
            )
        };
        let (_dir, path, mut client, _outbound_rx) = client_for(&config(
            "old",
            r#"local function run(on_exit) process.run("job", {}, function() end, on_exit) end
            run(function() run(note("job")) end)"#,
        ));
        let part = |source: &str| std::fs::write(path.with_file_name("part.lua"), source).unwrap();
        part("return 'one'");
        assert!(run_startup(&mut client));
        let content = |client: &RendererClient| {
            client.scene.surface("bar@TEST").unwrap().children[0]
                .properties
                .get("content")
                .unwrap()
                .as_string()
                .unwrap()
                .to_string_lossy()
        };
        let toggle = |client: &mut RendererClient| {
            let set = shared::SetState { name: "open".into(), write: shared::StateWrite::Toggle };
            assert_eq!(client.handle_frame(SupervisorFrame::SetState { id: 1, set }), FrameOutcome::Handled);
        };
        let ran = |client: &mut RendererClient| {
            client.re_resolve_if_dirty();
            client.lua().load("local all = table.concat(heard, ',') heard = {} return all").eval::<String>().unwrap()
        };
        let tick = |client: &RendererClient, at: u32| push(client, "clock", at, serde_json::json!({ "seconds": at }));

        toggle(&mut client);
        assert_eq!(ran(&mut client), "old state,old map");
        assert_eq!(content(&client), "open", "the handler's write lands in the same pass");

        // Written before the save and not yet heard: the change is the old handlers', whatever the
        // failed run and its killed child write.
        let failing = r#"process.run("sleep", { "9" }, function() end, function() open:set(true) end)
            open:set(true) state("fresh", 1):set(2) extra = 1 error("after the handlers")"#;
        toggle(&mut client);
        std::fs::write(&path, config("broken", failing)).unwrap();
        assert!(!client.reevaluate());
        assert_eq!(ran(&mut client), "old rescue,old state,old map");
        assert_eq!(content(&client), "closed");

        part("error('again')");
        assert!(!client.reevaluate());
        assert_eq!(ran(&mut client), "old job,old rescue", "the old child's own child outlived the first failure");
        tick(&client, 1);
        toggle(&mut client);
        assert_eq!(ran(&mut client), "old clock oldnilone,old state,old map", "each once after two failures");

        part("return 'two'");
        assert!(reload(&mut client, &path, &config("new", "heard[#heard + 1] = state('fresh', 1):get()")));
        assert_eq!(ran(&mut client), "1,new rescue", "a state only the failed run declared starts over");
        tick(&client, 2);
        toggle(&mut client);
        assert_eq!(ran(&mut client), "new clock newniltwo,new state,new map", "a good save drops the old ones");
    }

    /// A reload kills what the last evaluation started and runs each `on_exit(nil)` once, before the
    /// new top level; the Supervisor's output and exit frames still in flight reach no callback.
    #[test]
    fn a_reload_kills_the_last_evaluations_process_run_children() {
        use crate::lua::capability::tests::queued_command;
        let (_dir, _, mut client, mut rx) = client_for(
            r#"lines, exits = lines or 0, exits or 0
            exits_at_top = exits
            process.run("tail", { "-f", "log" }, function() lines = lines + 1 end,
                function(code) exits, last_code = exits + 1, code end)
            return panel { id = "bar", layer = "top" }"#,
        );
        assert!(run_startup(&mut client));
        let run = queued_command(&mut rx).expect("the top level ran a child");
        let output = |id| {
            SupervisorFrame::ProcessOutput(ProcessOutputLine {
                id,
                stream: shared::ProcessStream::Stdout,
                line: "x".into(),
            })
        };
        let _ = client.handle_frame(output(run.id));

        assert_eq!(client.handle_frame(SupervisorFrame::Reevaluate), FrameOutcome::ApplyPending);
        let kill = queued_command(&mut rx).expect("the reload killed the child");
        assert_eq!((kill.id, kill.params.action.as_str()), (run.id, "kill"));
        assert_eq!(queued_command(&mut rx).expect("the new evaluation ran its own").params.action, "run");
        let _ = client.handle_frame(output(run.id));
        let _ = client.handle_frame(SupervisorFrame::ProcessExited(ProcessExited { id: run.id, code: Some(0) }));

        let globals = client.lua().globals();
        assert_eq!(globals.get::<i64>("lines").unwrap(), 1, "no on_line after the kill");
        assert_eq!(globals.get::<i64>("exits").unwrap(), 1, "on_exit fires once");
        assert_eq!(globals.get::<i64>("exits_at_top").unwrap(), 1, "and before the new top level");
        assert!(globals.get::<mlua::Value>("last_code").unwrap().is_nil(), "with nil");
    }

    #[test]
    fn a_write_from_a_finalizer_in_the_gap_owes_a_pass_before_the_loop_sleeps() {
        let (_dir, _, mut client, _outbound_rx) = client_for(
            "seen = state('seen', 'no')
            return panel { id = 'bar', layer = 'top', child = text { content = seen } }",
        );
        assert!(run_startup(&mut client));
        client.re_resolve_if_dirty();
        assert!(client.next_wake_deadline().is_none());

        crate::lua::collector::collect(client.lua());
        crate::lua::collector::stop(client.lua());
        client
            .lua()
            .load("setmetatable({}, { __gc = function() seen:set('yes') end }) for i = 1, 5000 do local _ = { i } end")
            .exec()
            .unwrap();
        while client.collect_garbage(std::time::Duration::MAX) {}
        assert!(client.next_wake_deadline().is_some(), "the loop would sleep on a stale screen");
        assert!(client.re_resolve_if_dirty());
        assert!(client.next_wake_deadline().is_none());
    }

    #[test]
    fn a_reload_leaves_the_replaced_evaluations_garbage_to_the_gaps_between_frames() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shell.lua");
        let source = "setmetatable({}, { __gc = function() collected = true end })
            return panel { id = 'bar', layer = 'top', child = text { content = 'x' } }";
        std::fs::write(&path, source).unwrap();
        let (mut client, _outbound_rx) = test_client(&path);
        assert!(run_startup(&mut client));

        assert!(reload(&mut client, &path, source));
        let collected = || client.lua().globals().get::<Option<bool>>("collected").unwrap();
        assert_eq!(collected(), None, "the new frame waited for a collection");
        crate::lua::collector::collect(client.lua());
        assert_eq!(collected(), Some(true));
    }

    /// A reload forgets folded raises, so the failing handler of the new config logs in full again.
    #[test]
    fn a_reload_logs_a_repeating_raise_in_full_again() {
        const SHELL: &str = r#"
            timer(1, function() error("boom") end)
            return panel { id = "bar", layer = "top" }
        "#;
        let (_dir, path, mut client, _outbound_rx) = client_for(SHELL);
        assert!(run_startup(&mut client));
        let fire = |client: &RendererClient| {
            let day = std::time::Instant::now() + std::time::Duration::from_secs(86_400);
            crate::lua::timer::dispatch_due(client.loader.lua(), day);
            crate::lua::location::LOGGED.with_borrow(|lines| lines.last().cloned().unwrap_or_default())
        };

        assert!(fire(&client).contains("defined at"));
        assert!(reload(&mut client, &path, SHELL));
        let logged = fire(&client);
        assert!(logged.contains("defined at"), "the reload forgot the fold: {logged}");
    }

    fn folder_commands(rx: &mut mpsc::UnboundedReceiver<RendererFrame>) -> Vec<(String, Vec<serde_json::Value>)> {
        let mut cmds = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            if let RendererFrame::Command(env) = frame
                && env.params.capability == "folders"
            {
                cmds.push((env.params.action, env.params.arguments));
            }
        }
        cmds
    }

    #[test]
    fn reloading_reconciles_removed_folder_watches_preserves_kept_and_updates_filters() {
        let root = tempfile::tempdir().unwrap();
        let a = root.path().join("a").to_string_lossy().into_owned();
        let b = root.path().join("b").to_string_lossy().into_owned();
        let panel = r#"return panel { id = "bar", layer = "top" }"#;

        let init = format!(
            "mantle.folders:watch({a:?} .. '/', {{ 'jpg' }})\nmantle.folders:watch({b:?}, {{ 'png' }})\n{panel}"
        );
        let (_dir, path, mut client, mut rx) = client_for(&init);
        assert!(run_startup(&mut client));
        assert_eq!(
            folder_commands(&mut rx),
            [
                ("watch".into(), vec![serde_json::json!(format!("{a}/")), serde_json::json!(["jpg"])]),
                ("watch".into(), vec![serde_json::json!(b), serde_json::json!(["png"])]),
            ]
        );

        // Reload A+B -> only A (with trailing slash removed): unwatches B, keeps A without unwatch(A).
        let only_a = format!("mantle.folders:watch({a:?}, {{ 'jpg' }})\n{panel}");
        std::fs::write(&path, &only_a).unwrap();
        assert!(client.reevaluate());
        assert!(folder_commands(&mut rx).is_empty(), "folders stage until apply succeeds");
        assert!(client.handle_apply_pending());
        assert_eq!(
            folder_commands(&mut rx),
            [
                ("unwatch".into(), vec![serde_json::json!(b)]),
                ("watch".into(), vec![serde_json::json!(a), serde_json::json!(["jpg"])]),
            ]
        );

        // Filter update on kept A sends the new filter with no unwatch(A).
        assert!(reload(&mut client, &path, &format!("mantle.folders:watch({a:?}, {{ 'png' }})\n{panel}")));
        assert_eq!(
            folder_commands(&mut rx),
            [("watch".into(), vec![serde_json::json!(a), serde_json::json!(["png"])])]
        );

        // Repeated reload: command ordering preserved (`watch(B); unwatch(B); watch(A)`).
        let ordered =
            format!("mantle.folders:watch({b:?})\nmantle.folders:unwatch({b:?})\nmantle.folders:watch({a:?})\n{panel}");
        assert!(reload(&mut client, &path, &ordered));
        assert_eq!(
            folder_commands(&mut rx),
            [
                ("watch".into(), vec![serde_json::json!(b)]),
                ("unwatch".into(), vec![serde_json::json!(b)]),
                ("watch".into(), vec![serde_json::json!(a)]),
            ]
        );

        // Explicit unwatch without a prior watch in the same reload emits no duplicate unwatch.
        assert!(reload(&mut client, &path, &format!("mantle.folders:unwatch({a:?})\n{panel}")));
        assert_eq!(folder_commands(&mut rx), [("unwatch".into(), vec![serde_json::json!(a)])]);

        // Re-watch A, then drop A while unwatching B: A is still synthesized as dropped.
        assert!(reload(&mut client, &path, &only_a));
        let _ = folder_commands(&mut rx);
        assert!(reload(
            &mut client,
            &path,
            &format!("mantle.folders:watch({b:?})\nmantle.folders:unwatch({b:?})\n{panel}")
        ));
        assert_eq!(
            folder_commands(&mut rx),
            [
                ("unwatch".into(), vec![serde_json::json!(a)]),
                ("watch".into(), vec![serde_json::json!(b)]),
                ("unwatch".into(), vec![serde_json::json!(b)]),
            ]
        );

        // With no active watches left, a config without folders emits nothing.
        assert!(reload(&mut client, &path, panel));
        assert!(folder_commands(&mut rx).is_empty());

        // Dropping the last watch emits `unwatch(A)` even when the new config omits `mantle.folders`.
        assert!(reload(&mut client, &path, &only_a));
        let _ = folder_commands(&mut rx);
        assert!(reload(&mut client, &path, panel));
        assert_eq!(folder_commands(&mut rx), [("unwatch".into(), vec![serde_json::json!(a)])]);
    }

    #[test]
    fn failed_or_vetoed_reload_preserves_live_folder_watches_and_recovers_runtime_sends() {
        let root = tempfile::tempdir().unwrap();
        let a = root.path().join("a").to_string_lossy().into_owned();
        let b = root.path().join("b").to_string_lossy().into_owned();
        let c = root.path().join("c").to_string_lossy().into_owned();
        let d = root.path().join("d").to_string_lossy().into_owned();
        let locked_shell =
            format!("mantle.folders:watch({a:?})\nmantle.folders:watch({b:?})\n{}", lock_config("#101010FF"));
        let (_dir, path, mut client, mut rx) = client_for(&locked_shell);
        assert!(run_startup(&mut client));
        assert_eq!(folder_commands(&mut rx).len(), 2);

        // Mid-eval Lua error after unwatch(A) and watch(C): emits nothing, resets evaluating flag.
        std::fs::write(&path, format!("mantle.folders:unwatch({a:?})\nmantle.folders:watch({c:?})\nerror('boom')"))
            .unwrap();
        assert!(!client.reevaluate());
        assert!(folder_commands(&mut rx).is_empty());
        client.loader.lua().load(format!("mantle.folders:watch({c:?})\nmantle.folders:watch({d:?})")).exec().unwrap();
        assert_eq!(
            folder_commands(&mut rx),
            [("watch".into(), vec![serde_json::json!(c)]), ("watch".into(), vec![serde_json::json!(d)]),]
        );

        // Apply error while session-locked (removes password field): preserves {A, B, C, D}, emits nothing.
        client.set_session_locked(true);
        std::fs::write(
            &path,
            format!(
                r##"mantle.folders:watch({a:?})
                return {{ panel {{ id = "bar", layer = "top" }},
                    lock {{ id = "screen", child = column {{ background = "#101010FF", children = {{}} }} }} }}"##
            ),
        )
        .unwrap();
        assert!(client.reevaluate());
        assert!(!client.handle_apply_pending());
        assert!(folder_commands(&mut rx).is_empty());
        client.loader.lua().load(format!("mantle.folders:unwatch({c:?})")).exec().unwrap();
        assert_eq!(folder_commands(&mut rx), [("unwatch".into(), vec![serde_json::json!(c)])]);

        // Vetoed pending reload (`discard_pending`): stages nothing, preserves {A, B, D}.
        std::fs::write(&path, format!("mantle.folders:watch({c:?})\n{}", lock_config("#202020FF"))).unwrap();
        assert!(client.reevaluate());
        assert!(folder_commands(&mut rx).is_empty());
        client.discard_pending();
        assert!(client.pending_surfaces().is_none());
        assert!(folder_commands(&mut rx).is_empty());

        // Subsequent valid reload keeping only A unwatches B and runtime-added D, not already-unwatched C.
        assert!(reload(&mut client, &path, &format!("mantle.folders:watch({a:?})\n{}", lock_config("#202020FF"))));
        assert_eq!(
            folder_commands(&mut rx),
            [
                ("unwatch".into(), vec![serde_json::json!(b)]),
                ("unwatch".into(), vec![serde_json::json!(d)]),
                ("watch".into(), vec![serde_json::json!(a)]),
            ]
        );
    }
}
