//! The Renderer's main loop: bind the globals, build `App`, then poll Wayland, the Supervisor
//! socket and every timer until exit (ADR-0039).

use shared::SupervisorFrame;
use wayland_client::globals::registry_queue_init;

use super::lock::{EXIT_SUPERVISOR_GONE, supervisor_gone_report};
use super::output::{geometries_from, screens_payload};
use super::*;
use crate::client::FrameOutcome;
use crate::lua::signal::thread_cpu_time;

/// Ends the process on a dead Wayland connection, like the `EXIT_SUPERVISOR_GONE` arm below and for
/// the same reason: `std::process::exit` skips destructors. Returning an error instead unwinds `App`,
/// whose EGL surfaces and `wl_surface`s talk to the compositor that just left, which is how a log
/// out became a `khronos-egl` `unwrap()` panic and exit code 101.
/// TODO(timothee-haudebourg/khronos-egl#25): unwind through `App` instead once the init-time EGL wrappers return errors.
fn exit_because_the_compositor_is_gone(what_failed: &str, err: &dyn std::fmt::Display) -> ! {
    error!("{what_failed} failed ({err}); there is no compositor to talk to, so exiting");
    std::process::exit(shared::EXIT_COMPOSITOR_GONE);
}

/// Ends the process when the compositor lacks a global the shell cannot start without. A plain
/// error exit reads as a crash, which the Supervisor respawns into the same compositor for the
/// whole session; this code tells it to stop.
fn exit_because_the_compositor_lacks(global: &str, err: &dyn std::fmt::Display) -> ! {
    error!("the compositor does not support {global} ({err}), which the shell cannot run without; exiting");
    std::process::exit(shared::EXIT_COMPOSITOR_UNSUPPORTED);
}

/// Renderer main thread: Wayland, EGL, Lua, the retained `Scene`, and live signals (ADR-0039).
/// `inbound_rx` carries socket-decoded `SupervisorFrame`s; `outbound_tx` carries every frame this
/// thread sends back, including replies and lock reports.
pub fn run(
    generation_id: u32,
    mut inbound_rx: tokio::sync::mpsc::Receiver<SupervisorFrame>,
    outbound_tx: tokio::sync::mpsc::UnboundedSender<RendererFrame>,
    waker: crate::wake::Waker,
) -> Result<(), Box<dyn Error>> {
    // A missing socket is not a failure to report up: at session end the Supervisor outlives the
    // compositor briefly and respawns into a session that is already gone, which is where the three
    // `Error: NoCompositor` generations came from. Nothing is built yet, so there is nothing to
    // skip unwinding past; this is the same answer for the same reason.
    let conn = match Connection::connect_to_env() {
        Ok(conn) => conn,
        Err(err) => exit_because_the_compositor_is_gone("connecting to the Wayland display", &err),
    };
    let (globals, mut event_queue) = registry_queue_init::<App>(&conn)?;
    let qh = event_queue.handle();
    let display = conn.backend().display_ptr();

    let compositor_state = CompositorState::bind(&globals, &qh)
        .unwrap_or_else(|err| exit_because_the_compositor_lacks("wl_compositor", &err));
    let layer_shell = LayerShell::bind(&globals, &qh)
        .unwrap_or_else(|err| exit_because_the_compositor_lacks("zwlr_layer_shell_v1", &err));
    // Mandatory: every compositor advertises `wl_shm`.
    let shm = Shm::bind(&globals, &qh).unwrap_or_else(|err| exit_because_the_compositor_lacks("wl_shm", &err));
    // One process-wide shaping handle; `RendererClient` gets a clone (ADR-0039 decision 3).
    // `Loader::new()` stays here because `mlua::Lua` is `!Send`.
    let shaping = ShapingHandle::spawn();
    shaping.probe_in_background(waker.clone());
    let client = RendererClient::start(shaping.clone(), outbound_tx.clone(), generation_id, waker.clone())?;

    let mandatory = (compositor_state, layer_shell, shm);
    let mut app = App::new(conn, &globals, &qh, mandatory, client, shaping, outbound_tx, generation_id, waker.clone());
    app.hyprland = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some_and(|v| !v.is_empty());
    app.caret_blink = input::caret_blink();
    app.trim.request(std::time::Instant::now());

    // Binding delivers outputs and seat capabilities as a burst; two roundtrips populate the
    // initial output list (`output = "all"` expands per monitor) and keyboard capability.
    event_queue.roundtrip(&mut app)?;
    event_queue.roundtrip(&mut app)?;

    // Seed `screens` before evaluation (ADR-0041 decision 2): configs loop over it during the
    // first pass, so seeding after evaluation would declare no per-monitor panels.
    let screens = app.screens(None);
    let outputs = geometries_from(&screens);
    app.image_cache.set_texture_budget(output::texture_budget(&screens));
    app.client.set_screens(screens_payload(&screens));
    let specs = app.client.run_startup_evaluation();
    // A failed one may have stopped before naming its file.
    if specs.is_some() {
        app.client.send_outputs_file();
    }
    let specs = specs.unwrap_or_default();
    // Set the declared font chain after evaluation but before first paint; `TextPainter` loads it
    // lazily, and `set_chain` rebuilds instead of respawning. No declaration keeps the default.
    // A family a node names by hand is not resolved here: it lands on first sight (ADR-0144).
    let (chain, files) = crate::lua::fonts::declared_chain(app.client.lua());
    app.shaping.set_chain(&chain, &files);
    crate::image::icons::reload(crate::lua::icon_theme::declared(app.client.lua()));
    // 100 ms: about 6 `fc-match` calls at 15 ms each (#110).
    let mut inline_lookups = true;
    app.shaping.look_up_inline_until(Some(std::time::Instant::now() + std::time::Duration::from_millis(100)));
    // What the startup pass below measures against. The loop keeps its own count: a narrowed pass
    // re-lays only its instances, so the scene's own record cannot say the rest are current.
    let mut font_generation = app.shaping.font_generation();
    let instances = expand_instances(&specs, &outputs);
    warn_unmatched_outputs(&specs, &outputs);
    app.client.set_instances(instances.clone());
    // The first resolve validates only: it runs before any surface binds, so instances use output
    // logical sizes and are never painted. Evaluation/apply already log and
    // set rescue; this adds the consequence.
    if !app.client.apply_instances() {
        warn!(
            "no scene was applied at startup; surfaces still bind, and paint nothing until a reload or a push produces one"
        );
    }

    app.create_surfaces(&qh, &specs, &instances);
    // Output events can now reconcile against an evaluated scene.
    app.startup_complete = true;

    // Both `None` unless `mantle --profile`.
    let mut profile = idle_profile::IdleProfile::from_env();
    let mut memory = memory_profile::MemoryProfile::from_env();
    let mut node_high_water = 0;

    loop {
        // `then` leaves the clock unread while the profile is off, as `idle_profile` promises.
        let dispatch_started = profile.is_some().then(thread_cpu_time).flatten();
        let dispatched = match event_queue.dispatch_pending(&mut app) {
            Ok(count) => count > 0,
            // Only an I/O failure means the connection itself is gone. A `BadMessage` or a
            // `Protocol` error is this Renderer's own bug against a compositor that is still there,
            // so it keeps propagating and stays a reportable crash.
            Err(wayland_client::DispatchError::Backend(wayland_client::backend::WaylandError::Io(err))) => {
                exit_because_the_compositor_is_gone("dispatching Wayland events", &err)
            }
            Err(err) => return Err(err.into()),
        };
        // libwayland's default queue belongs to the app, and wayland-rs only dispatches its own
        // queue, so events libraries leave there would pile up forever: egl-wayland2 parks each
        // `wl_buffer` there under explicit sync, about 4 releases a second (NVIDIA/egl-wayland2#56).
        // SAFETY: `display` is the live connection `conn` owns, used on its dispatching thread.
        unsafe { wl_display_dispatch_pending(display.cast()) };
        app.finish_paste();
        app.finish_drop();
        if let Some(started) = dispatch_started
            && let Some(ended) = thread_cpu_time()
            && let Some(profile) = profile.as_mut()
        {
            profile.dispatch(ended.saturating_sub(started));
        }
        if app.exit {
            break;
        }
        // Before the turn reads `field_input_changed`, so a repeat lands in this turn's repaint
        // rather than waiting for the next wake.
        app.fire_due_repeat();
        app.expire_drag_out(std::time::Instant::now());
        app.request_due_captures();
        // Drain every `SupervisorFrame` (ADR-0039), coalescing snapshot bursts into one wake. A
        // dead socket is distinct from an empty one (ADR-0059 decision 1), or the Renderer could
        // block in `poll` with no capability source.
        loop {
            let frame = match inbound_rx.try_recv() {
                Ok(frame) => frame,
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                // `std::process::exit` skips `SessionLockInner::Drop`, whose bare destroy is
                // `invalid_destroy` after `locked`; skipping the destructor closes the connection
                // instead, logged as an ordinary lock client death. Dropping `App` would kill it.
                // Use `is_some()`, not SCTK's dispatch-lagging `is_locked()`: over-reporting a VT
                // is safer than claiming the shell died behind an inaccessible lock screen.
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    // Flush decided requests before exit: `lock` only enqueues, and the normal
                    // flush is below this drain. Otherwise `session_lock = Some` could outlive an
                    // unsent request. `std::process::exit` skips SCTK's destructor.
                    if let Err(err) = event_queue.flush() {
                        warn!(
                            "the last flush before exiting failed ({err}); a session lock requested in this same turn may never have reached the compositor"
                        );
                    }
                    error!("{}", supervisor_gone_report(app.session_lock.is_some()));
                    std::process::exit(EXIT_SUPERVISOR_GONE);
                }
            };
            match app.client.handle_frame(frame) {
                FrameOutcome::Handled => {}
                FrameOutcome::ApplyPending => app.apply_pending(&qh, None),
                FrameOutcome::PolkitRequestChanged => app.prune_secure_focus_after_resolve(),
                FrameOutcome::IconThemeChanged => {
                    app.mark_surfaces_stale_where(crate::layout::paint::DisplayList::draws_an_icon)
                }
                FrameOutcome::Inject { id, inject } => {
                    let outcome = match app.inject_input(&inject) {
                        Ok(()) => shared::CallOutcome::Returned(serde_json::Value::Null),
                        Err(why) => {
                            warn!("`mantle input {}` refused: {why}", inject.surface);
                            shared::CallOutcome::Failed(why)
                        }
                    };
                    let result = RendererFrame::CallResult(shared::CallResult { id, outcome });
                    if let Err(err) = app.outbound_tx.send(result) {
                        error!("failed to answer `mantle input {}`: {err}", inject.surface);
                    }
                }
                // Service immediately: lock declaration is tracked-surface state, not a
                // capability-push result (ADR-0052 decision 3), and deferring weakens "secure now".
                FrameOutcome::SetSessionLock(command) => app.set_session_lock(&qh, command),
            }
            if app.exit {
                break;
            }
        }
        if app.exit {
            break;
        }
        // Once after the drain, `DirtyFlag::take` coalesces snapshot bursts into one `Scene::apply`
        // (ADR-0044 decision 2). The push itself is the wakeup (ADR-0124). Staging and
        // repainting are one commit: the latter's `swap_buffers` carries layer/input/map changes;
        // per-field commits would show the compositor a half-updated surface.
        let mut phases = idle_profile::Phases::start(profile.is_some());
        app.client.fire_due_timers();
        app.process_accessibility_actions();
        app.client.poll_off_thread();
        // Text shaped with boxes before a face landed measures differently now (#55).
        let fonts = app.shaping.font_generation();
        if fonts != font_generation {
            font_generation = fonts;
            app.client.mark_dirty();
        }
        app.client.wake_due_signals();
        // A frame callback is the tween clock (ADR-0145). Taken every turn so a callback that
        // arrives with a push is answered by this repaint, not repeated next turn.
        let now = std::time::Instant::now();
        app.wake_holds(now);
        let dispatched = app.wake_finger(now) || dispatched;
        let due = std::mem::take(&mut app.animation_frames_due);
        // Before the pass, so a reader of a smooth scroll lays out from the offset this frame draws.
        let scrolled = app.client.advance_scrolls(&due, now);
        if !scrolled.is_empty() {
            app.mark_surfaces_stale(&scrolled);
            app.apply_resolved_surface_state_for(&[&scrolled]);
        }
        // `apply_instances` and `handle_apply_pending` also resolve, from dispatch, where `ms
        // resolve` is not running. Dropped rather than reported, so the split stays a breakdown of
        // the phase and never sums past it.
        let _ = app.client.take_resolve_split();
        phases.mark_handlers();
        // Not folded into `re_resolved`: only a pass can change a tree, so only a pass rules out the
        // narrowed repaint and makes every surface's protocol state worth re-deriving.
        let (passed, targeted_instances) = resolve_turn(&mut app);
        if passed && (app.image_cache.has_node_clocks() || app.image_cache.holds_samplers()) {
            app.image_cache.forget_idle_node_clocks(app.client.scene());
        }
        phases.mark_resolve(app.client.take_resolve_split());
        let ticked = if due.is_empty() { Vec::new() } else { app.client.tick_animations(&due, now) };
        phases.mark_tick(app.client.take_tick_split());
        let re_resolved = passed || !ticked.is_empty() || !scrolled.is_empty();
        app.apply_seeds();
        app.apply_text_requests();
        app.apply_focus_request();
        app.send_toplevel_state_requests();
        app.apply_field_actions();
        app.sync_selection();
        if re_resolved {
            settle_focus_after_resolve(&mut app);
        }
        app.sync_text_input();
        app.sync_accessibility(re_resolved);
        // Take unconditionally so a keystroke arriving with a push is covered by this repaint, not
        // repeated next turn.
        app.repaint_caret_if_it_flipped();
        let typed_surfaces = std::mem::take(&mut app.field_input_surfaces);
        let typed = !typed_surfaces.is_empty();
        // A decode, or a file rewritten in place, changes neither retained properties nor a list
        // that names the file, so it is its own repaint/invalidation (ADR-0122).
        let landed = app.image_cache.poll();
        if !landed.is_empty() {
            // The cue to repaint, and nothing more: what each node is now showing is settled by
            // the paint that follows, which is the only thing holding the exact cache keys
            // (ADR-0183).
            app.mark_surfaces_landed(&landed);
        }
        // A capture frame lands from a `Dispatch` callback during `dispatch_pending` above, with
        // no GL context to upload it (ADR-0039); this is its repaint cue, the same role `landed`
        // plays for a decode.
        let captured = app.capture_cache.poll();
        if !captured.is_empty() {
            app.mark_surfaces_stale_where(|list| list.captures_any_of(&captured));
        }
        // What protocol state this turn owes; `surface_state_for_turn` carries the reasoning.
        let state = turn::surface_state_for_turn(
            passed,
            targeted_instances.is_some(),
            !ticked.is_empty(),
            app.input_serial.is_some(),
        );
        match state.scope {
            turn::StateScope::Everything => app.apply_resolved_surface_state(),
            turn::StateScope::Targeted => {
                if let Some(ref ids) = targeted_instances {
                    app.apply_resolved_surface_state_for(&[ids, &ticked]);
                }
            }
            turn::StateScope::Ticked => app.apply_resolved_surface_state_for(&[&ticked]),
            turn::StateScope::Nothing => {}
        }
        if state.popup_latch {
            app.apply_popup_visibility_for_armed_input();
        }
        app.reset_closed_surfaces();
        if re_resolved {
            // Hover signals follow layout; `on_hover` follows the pointer (ADR-0112 amendment).
            app.refresh_hover_after_layout();
        }
        phases.mark_surface_state();
        // Which surfaces this turn owes the screen; `repaint_for_turn` carries the reasoning.
        match turn::repaint_for_turn(turn::TurnChanges {
            passed,
            targeted: targeted_instances.is_some(),
            ticked: !ticked.is_empty(),
            stale: app.has_stale_surfaces(),
            typed,
        }) {
            turn::Repaint::Narrowed => app.repaint_surfaces_named(&[
                targeted_instances.as_deref().unwrap_or_default(),
                &ticked,
                &typed_surfaces,
            ]),
            turn::Repaint::Everything => app.repaint_mapped_surfaces_where(|_| true),
            turn::Repaint::Nothing => {}
        }
        app.finish_reload();
        phases.mark_repaint(app.take_repaint_split());
        // Skip focus maintenance on a truly idle turn (ADR-0124): it walks the focused scope's trees
        // for fields.
        let active = dispatched || re_resolved || typed || !landed.is_empty();
        let freed = app.image_cache.take_freed();
        if freed || (passed && shed_nodes(&mut node_high_water, app.client.scene().census().1)) {
            app.trim.request(std::time::Instant::now());
        }
        // Disarm after the turn, not only when active: `dispatch_pending` armed this serial and
        // `apply_resolved_surface_state` is its only reader. This enforces ADR-0049's one-turn
        // real-input window.
        app.input_serial = None;
        app.key_serial = None;
        if active {
            let focus_started = profile.is_some().then(thread_cpu_time).flatten();
            // A turn that does not search still counts in `focus_turns` and its CPU.
            let searched = settle_focus_after_turn(&mut app);
            if let Some(started) = focus_started
                && let Some(ended) = thread_cpu_time()
                && let Some(profile) = profile.as_mut()
            {
                profile.focus(ended.saturating_sub(started), searched);
            }
        }
        if inline_lookups && app.surfaces_drawn > 0 {
            inline_lookups = false;
            app.shaping.look_up_inline_until(None);
        }
        if let Some(profile) = profile.as_mut() {
            // After focus maintenance so a turn's focus cost reports in its own window, and
            // still before breaking, so an exiting turn is reported.
            profile.turn(
                idle_profile::Turn {
                    dispatched,
                    re_resolved: passed,
                    ticked: !ticked.is_empty(),
                    typed,
                    decoded: !landed.is_empty(),
                    painted: re_resolved || typed || !landed.is_empty(),
                    drawn: std::mem::take(&mut app.surfaces_drawn),
                },
                phases,
            );
        }
        if let Some(memory) = memory.as_mut() {
            // The closure keeps the scene walk and the cache locks off every turn but the one
            // that reports; see `memory_profile`.
            memory.maybe_report(|| census(&app));
        }
        // Never under the read guard below: NVIDIA's EGL makes a Wayland roundtrip for the new size, and
        // that waits for the guard's own thread to read.
        app.release_still_backgrounds();
        if app.exit {
            break;
        }
        // This is the flush that actually caught the log out: it propagated, `run` returned, and
        // `App`'s destructor then drove EGL into a compositor that was gone.
        let mut wayland_events = nix::poll::PollFlags::POLLIN;
        match event_queue.flush() {
            // The socket is full, not gone: libwayland keeps the rest, and it goes out once there is room.
            Err(wayland_client::backend::WaylandError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => {
                wayland_events |= nix::poll::PollFlags::POLLOUT;
            }
            Err(wayland_client::backend::WaylandError::Io(err)) => {
                exit_because_the_compositor_is_gone("flushing the Wayland queue", &err)
            }
            // A protocol error has already closed the connection; ignored, this loop spun on it.
            Err(err) => return Err(err.into()),
            Ok(()) => {}
        }
        if let Some(guard) = event_queue.prepare_read() {
            let fd = guard.connection_fd();
            // Collect Lua garbage and hand glibc's free lists back to the OS once something freed in
            // bulk and the releases stopped, whatever timer is pending: a text tick frees nothing
            // worth a full GC. Before the deadline so a trim that just ran leaves no wake behind.
            // ponytail: a trim can land between two animation frames, one frame's hitch per release.
            if app.trim.take_due(std::time::Instant::now()) {
                let _ = app.client.lua().gc_collect();
                // SAFETY: plain one-integer FFI. `malloc_trim` locks the arenas itself and only
                // `madvise`s pages the allocator already holds free, never live chunks.
                #[cfg(target_env = "gnu")]
                unsafe {
                    libc::malloc_trim(0);
                }
            }
            // No timeout while idle (ADR-0124): the connection fd, the waker (Supervisor frames,
            // landed decodes, socket-thread exit) and inotify (ADR-0371) wake it. A timeout is armed
            // only while something is pending: a `delay` or `pulse` window (ADR-0146, ADR-0153), an
            // animated image's next frame (ADR-0233), a trim (ADR-0292), a polled image's recheck.
            let mut fds = [
                nix::poll::PollFd::new(fd, wayland_events),
                nix::poll::PollFd::new(waker.fd(), nix::poll::PollFlags::POLLIN),
                nix::poll::PollFd::new(app.image_cache.watch_fd().unwrap_or(waker.fd()), nix::poll::PollFlags::POLLIN),
            ];
            let deadline = app
                .client
                .next_wake_deadline()
                .into_iter()
                .chain(app.next_stale_deadline())
                .chain(app.image_cache.next_recheck())
                .chain(app.next_hold_deadline())
                .chain(app.next_finger_deadline())
                .chain(app.next_repeat_deadline())
                .chain(app.next_caret_deadline())
                .chain(app.drag_out_deadline())
                .chain(app.captures.next_request_deadline())
                .chain(app.trim.deadline())
                .chain(app.next_still_deadline())
                .min();
            let timeout = deadline.map_or(nix::poll::PollTimeout::NONE, |due| {
                crate::wake::poll_timeout(due.saturating_duration_since(std::time::Instant::now()))
            });
            let woke = matches!(nix::poll::poll(&mut fds, timeout), Ok(n) if n > 0);
            // Room to write is nothing to read; an error or a hangup still is.
            let readable = fds[0].revents().is_some_and(|events| events.intersects(!nix::poll::PollFlags::POLLOUT));
            let wayland_ready = woke && readable;
            let waker_ready = woke && fds[1].any().unwrap_or(false);
            if let Some(profile) = profile.as_mut() {
                // A file event counts with the waker; without inotify `fds[2]` is the waker again.
                let file_ready = woke && fds[2].any().unwrap_or(false);
                profile.wake(idle_profile::Wake { wayland: wayland_ready, waker: waker_ready || file_ready });
            }
            if woke {
                if wayland_ready {
                    match guard.read() {
                        // The read side, and the one a killed compositor actually reaches first:
                        // `poll` reports the fd readable because the peer closed it, and the read
                        // that follows is what sees the broken pipe.
                        Err(wayland_client::backend::WaylandError::Io(err)) => {
                            exit_because_the_compositor_is_gone("reading from the Wayland connection", &err)
                        }
                        Err(err) => return Err(err.into()),
                        Ok(_) => {}
                    }
                }
                // Drain before the turn; a wake arriving during the turn remains counted.
                if waker_ready {
                    waker.drain();
                }
            }
            // The guard drops here; an unread guard yields no events next iteration.
        }
    }

    // While a context is still current, and only here: a config shader's program outlives every
    // generation, so nothing earlier owns its end (ADR-0184). A context already gone took its
    // objects with it, which is why this is an orderly teardown and not a recovery.
    if let (Some(egl), Some(gl)) = (app.egl.as_ref(), app.gl.as_ref()) {
        use glow::HasContext;
        let active = if egl.instance.get_current_context() == Some(egl.context) {
            true
        } else {
            let surf = app.surfaces.iter().find_map(|s| s.bound.as_ref().map(|b| b.egl_surface));
            egl.make_current(surf, Some(egl.context)).is_ok()
        };
        // SAFETY: active is true only when the GL context was confirmed current on this thread.
        let not_lost = active && unsafe { gl.get_error() } != glow::CONTEXT_LOST;
        if not_lost {
            // SAFETY: this is the context every paint bound, on the one thread that ever bound it.
            unsafe { app.shader_stage.destroy(gl) };
        }
    }
    Err("stopped on an EGL/GPU failure, the only thing that sets `app.exit`".into())
}

/// This turn's pass, or a lock acquisition's from the drain, and the instances it re-resolved
/// (`None`: all). After a lock's, all: the two passes may have narrowed to different instances.
pub(super) fn resolve_turn(app: &mut App) -> (bool, Option<Vec<String>>) {
    let for_lock = std::mem::take(&mut app.resolved_for_lock);
    let passed = app.client.re_resolve_if_dirty() || for_lock;
    (passed, if passed { app.client.take_last_resolved().filter(|_| !for_lock) } else { None })
}

/// Focus upkeep after a re-resolve or tick, which may have hidden, moved or removed a focused node.
/// Runs after `resolve_turn`, the tick and `apply_field_actions`, and before `sync_text_input`,
/// which reports the focus this leaves.
pub(super) fn settle_focus_after_resolve(app: &mut App) {
    app.prune_secure_focus_after_resolve();
    app.drop_unusable_text_field_focus();
    app.fit_focused_field_if_rewrapped();
    app.prune_control_focus();
    // After every prune, so a newly bound or just-cleared `focused` slot reads right.
    app.sync_focused();
}

/// Once per active turn, after the repaint: scrubs a secure field whose surface was torn down before
/// a later keystroke notices (`App::apply_secure_key` remains the load-bearing check), then arms
/// fields that appeared under keyboard focus that already arrived. Returns whether it searched for
/// them, for the idle profile.
pub(super) fn settle_focus_after_turn(app: &mut App) -> bool {
    app.drop_secure_focus_if_its_surface_is_gone();
    // Sample after the cleanup above: clearing secure focus can enable a search.
    let searched = app.focus.keyboard.is_some() && app.focus.secure.is_none();
    // One walk serves both: nothing between them moves focus or popups.
    if searched {
        let scope = app.keyboard_focus_scope();
        app.arm_secure_focus_if_the_scope_now_declares_one(&scope);
        app.arm_autofocus_if_unfocused(&scope);
    }
    app.sync_text_input();
    searched
}

/// Whether the scene's `nodes` fell a quarter below the most it held since it last shed, which
/// is a closed list or a reload's leftovers, not a clock tick; the mark restarts at `nodes`.
fn shed_nodes(high_water: &mut usize, nodes: usize) -> bool {
    let shed = nodes < *high_water - *high_water / 4;
    *high_water = if shed { nodes } else { (*high_water).max(nodes) };
    shed
}

/// Reads every subsystem that owns heap into one [`memory_profile::Census`], at one instant so the
/// columns are comparable. `malloc` is left default: `MemoryProfile` reads `mallinfo2` itself,
/// after this returns, so the arena totals include whatever this walk allocated rather than
/// missing it.
fn census(app: &App) -> (memory_profile::Census, memory_profile::Surfaces) {
    let image = app.image_cache.census();
    let (shape_entries, shape_bytes) = app.shaping.census();
    let (surfaces, nodes, properties) = app.client.scene().census();
    let (pool_images, pool_bytes, layers, layer_bytes) =
        app.text_painter.as_ref().map_or_else(Default::default, |painter| painter.census());
    let census = memory_profile::Census {
        image_bytes: image.resident_bytes as u64,
        image_ready: image.ready as u64,
        image_pending: image.pending as u64,
        image_failed: image.failed as u64,
        image_evicted: image.evicted as u64,
        image_landed: image.landed as u64,
        shape_entries: shape_entries as u64,
        shape_bytes: shape_bytes as u64,
        lua_bytes: app.client.lua().used_memory() as u64,
        scene_surfaces: surfaces as u64,
        scene_nodes: nodes as u64,
        scene_properties: properties as u64,
        pool_images: pool_images as u64,
        pool_bytes: pool_bytes as u64,
        layers: layers as u64,
        layer_bytes: layer_bytes as u64,
        malloc: shared::Malloc::default(),
    };
    (census, memory_profile::Surfaces(app.client.scene().census_by_surface()))
}

unsafe extern "C" {
    /// libwayland's dispatch of the default queue; wayland-rs exposes only its own queue's.
    fn wl_display_dispatch_pending(display: *mut std::ffi::c_void) -> std::ffi::c_int;
}
