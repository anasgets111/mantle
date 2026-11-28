use std::borrow::Cow;

use shared::{debug, error, notice, warn};

use super::RendererClient;
use crate::layout::Scene;
use crate::layout::instance::SurfaceInstance;
use crate::layout::node::SurfaceSpec;
use crate::lua;
use crate::lua::capability::CommandSender;

impl RendererClient {
    /// Applies the last evaluation to current instances, setting rescue on failure. Returns whether
    /// any surface applied, so `crate::wayland::run` can log a startup that applied nothing.
    /// Instances come only from [`Self::set_instances`]. A failure answers `CanLock(false)`, which
    /// a replacement's Supervisor holds a suspend for.
    pub fn apply_instances(&mut self) -> bool {
        let Some(output) = self.state.applied_output.as_ref() else {
            self.commands.set_can_lock(false);
            return false;
        };
        let applied = self.scene.apply_locked(
            &output.surfaces,
            &self.instances,
            &self.shaping,
            self.loader.lua(),
            self.holds_session_lock,
            false,
        );
        match applied {
            Ok(failed) => {
                log_applied_surfaces(&self.scene, &self.instances);
                start_secure_submit_capabilities(&self.scene, &self.instances, &self.commands);
                self.note_pass(failed.map(|err| err.to_string()));
                // Consume `set_screens`'s pre-evaluation seed (ADR-0041 decision 2) only after
                // success; a failed apply leaves it for the next one.
                self.dirty.take();
                self.last_resolved = None;
                self.settle_layout();
                lua::signal::promote_states(self.loader.lua());
                true
            }
            Err(err) => {
                error!("startup shell.lua evaluated but failed to apply to the scene: {err}");
                self.rescue_applied_output(Some(&err.to_string()));
                self.commands.set_can_lock(false);
                false
            }
        }
    }

    /// Applies `state.pending`. Returns whether the scene took it.
    pub fn handle_apply_pending(&mut self) -> bool {
        let Some((output, specs)) = self.state.pending.take() else {
            return false;
        };
        match self.scene.apply_locked(
            &output.surfaces,
            &self.instances,
            &self.shaping,
            self.loader.lua(),
            self.holds_session_lock,
            true,
        ) {
            Ok(_) => {
                self.drop_orphan_scrolls();
                notice!("shell reloaded");
                log_applied_surfaces(&self.scene, &self.instances);
                start_secure_submit_capabilities(&self.scene, &self.instances, &self.commands);
                self.set_rescue_state(false, "");
                log_re_resolve(&mut self.re_resolve_failure, None);
                self.state.applied_specs = specs;
                // ADR-0044 decision 2 re-resolve target.
                self.state.applied_output = Some(output);
                // The poll loop repaints on `re_resolve_if_dirty`.
                crate::lua::signal::reset_read_tracker(self.loader.lua());
                self.dirty.mark();
                self.last_resolved = None;
                self.settle_layout();
                lua::timer::promote(self.loader.lua());
                lua::signal::promote_states(self.loader.lua());
                self.commands.promote_folders_evaluation();
                true
            }
            Err(err) => {
                lua::timer::discard(self.loader.lua());
                self.commands.discard_folders_evaluation();
                error!("the re-evaluated config failed to apply, keeping the prior scene: {err}");
                // Not `rescue_applied_output`: this failure is the pending evaluation's, which a
                // re-resolve of the prior scene cannot clear.
                self.set_rescue_state(true, &err.to_string());
                false
            }
        }
    }

    /// The pending evaluation's specs, and the declared ids whose fingerprint the applied set lacks:
    /// their protocol objects cannot be reused.
    pub fn pending_surfaces(&self) -> Option<(Vec<SurfaceSpec>, Vec<String>)> {
        let (_, specs) = self.state.pending.as_ref()?;
        let applied = &self.state.applied_specs;
        let rebuilt = specs
            .iter()
            .filter(|spec| !applied.iter().any(|old| old.fingerprint() == spec.fingerprint()))
            .map(|spec| spec.declared_id().to_string())
            .collect();
        Some((specs.clone(), rebuilt))
    }

    /// Re-runs `Scene::apply` against `state.applied_output` after a live signal marks the scene
    /// dirty (ADR-0044 decision 2). Never touches `shell.lua`: the retained tree holds its signals,
    /// readable through this client's field ordering and decision 1's resolve-at-layout-time rule.
    /// Called once per poll turn after inbound frames; `DirtyFlag::take` coalesces pushes. Returns
    /// whether it re-resolved; `false` means clean or failed.
    /// A scroll offset the pass clamped or revealed under a getter re-resolves its readers once more
    /// this turn: the clamp depends on sizes that depend on the offset.
    // ponytail: one follow-up, a second clamp waits for the next write; upgrade: a capped fixed point.
    pub fn re_resolve_if_dirty(&mut self) -> bool {
        // Wheel clamps applied in place: no Lua reader by construction.
        self.dirty.take_quiet();
        let passed = self.pass_if_dirty();
        let settled = if passed { self.scene.read_by_lua(self.dirty.take_quiet()) } else { Vec::new() };
        if !settled.is_empty() {
            for cell in settled {
                self.dirty.mark_cell(cell);
            }
            let first = self.last_resolved.take();
            self.last_resolved = if self.pass_if_dirty() {
                first.zip(self.last_resolved.take()).map(|(mut ids, more)| {
                    ids.extend(more);
                    ids.sort();
                    ids.dedup();
                    ids
                })
            } else {
                first
            };
        }
        if !self.layout_follow_up {
            lua::signal::EvaluationMemo::forget_carried(self.loader.lua());
        }
        passed
    }

    /// A popup's parent is known only at open. Resolve just that instance so a grab can use the
    /// arming serial in the same turn, without consuming other surfaces' pending work.
    pub fn resolve_popup_bounds(&mut self, id: &str, axes: (bool, bool), ceiling: crate::layout::LogicalSize) -> bool {
        let Some(instance) = self.instances.iter_mut().find(|instance| instance.instance_id == id) else {
            return false;
        };
        let mut bounded = instance.clone();
        if axes.0 {
            bounded.available.width = ceiling.width;
        }
        if axes.1 {
            bounded.available.height = ceiling.height;
        }
        if bounded.available == instance.available {
            return true;
        }
        let Some(output) = self.state.applied_output.as_ref() else {
            return false;
        };
        let lua = self.loader.lua();
        let memo = lua::signal::EvaluationMemo::resume(lua);
        let result = self.scene.apply_locked(
            &output.surfaces,
            std::slice::from_ref(&bounded),
            &self.shaping,
            lua,
            self.holds_session_lock,
            false,
        );
        drop(memo);
        match result {
            Ok(warning) => {
                if let Some(warning) = warning {
                    warn!("{id}: {warning}");
                }
                *instance = bounded;
                self.mark_layout_readers();
                true
            }
            Err(err) => {
                warn!("{id}: could not measure popup for its parent: {err}");
                false
            }
        }
    }

    fn pass_if_dirty(&mut self) -> bool {
        // Every writer of this turn has returned, so no handler runs inside one (ADR-0288).
        lua::signal::run_state_handlers(self.loader.lua());
        self.owes_pass = false;
        // Check before taking the flag: a failed first apply must not swallow pushes and stay blank
        // until an inotify edit forces reevaluation.
        let Some(output) = self.state.applied_output.as_ref() else {
            return false;
        };
        // Keeps the memo table alive across `take_scope` and the subsequent `apply_locked`,
        // handing over evaluated computeds so they evaluate exactly once per dirty push, and
        // from a pass to its follow-up.
        let _memo = crate::lua::signal::EvaluationMemo::resume(self.loader.lua());
        // After a failure the read tracker is reset, so any mark retries the whole scene.
        let scope = if self.holds_session_lock || self.re_resolve_failure.is_some() {
            if !self.dirty.take() {
                drop(_memo);
                return false;
            }
            crate::lua::signal::DirtyScope::All
        } else {
            self.dirty.take_scope(self.loader.lua())
        };
        let (resolved_scope, instances) = match scope {
            // Also a follow-up whose moved rects nobody reads, which ends the chain.
            crate::lua::signal::DirtyScope::Clean => {
                drop(_memo);
                // A request on a signal no container reads re-lays out no instance.
                self.drop_orphan_scrolls();
                self.layout_follow_up = false;
                return false;
            }
            crate::lua::signal::DirtyScope::All => (None, Cow::Borrowed(self.instances.as_slice())),
            crate::lua::signal::DirtyScope::Instances(ids) => {
                let filtered: Vec<SurfaceInstance> = self
                    .instances
                    .iter()
                    .filter(|inst| ids.iter().any(|id| id == &inst.instance_id))
                    .cloned()
                    .collect();
                if filtered.is_empty() {
                    drop(_memo);
                    self.dirty.mark();
                    return false;
                }
                (Some(ids), Cow::Owned(filtered))
            }
        };
        let applied = self.scene.apply_locked(
            &output.surfaces,
            &instances,
            &self.shaping,
            self.loader.lua(),
            self.holds_session_lock,
            false,
        );
        drop(_memo);
        // No re-mark on failure: only a change can fix it, and the wakes between changes cannot.
        let failed = match applied {
            Ok(failed) => failed,
            Err(err) => {
                self.note_pass(Some(err.to_string()));
                return false;
            }
        };
        self.drop_orphan_scrolls();
        start_secure_submit_capabilities(&self.scene, &instances, &self.commands);
        self.note_pass(failed.map(|err| err.to_string()));
        self.last_resolved = resolved_scope;
        self.settle_layout();
        dump_layout_if_asked(&self.scene);
        true
    }

    /// Decided after a pass, not at the call, so a request made with the area it scrolls is consumed
    /// first; a request no surface's tree holds a container for is dropped.
    fn drop_orphan_scrolls(&self) {
        self.dirty.drop_orphan_requests(|cell| self.scene.holds_scroll(cell));
    }

    /// Logs a pass's failure once per run and holds rescue, or clears both when every surface
    /// applied. Failed instances keep their prior trees; the tracker reset makes every mark retry
    /// the whole scene until one applies.
    fn note_pass(&mut self, failure: Option<String>) {
        log_re_resolve(&mut self.re_resolve_failure, failure.clone());
        self.rescue_applied_output(failure.as_deref());
        if failure.is_some() {
            crate::lua::signal::reset_read_tracker(self.loader.lua());
        }
    }

    /// Sets rescue for a failure to apply `applied_output`, or clears one when it applies. Any other
    /// rescue describes a file or lock the prior scene's success says nothing about.
    fn rescue_applied_output(&mut self, failed: Option<&str>) {
        match failed {
            Some(err) => {
                self.set_rescue_state(true, err);
                self.rescue_is_applied_output = true;
            }
            None if self.rescue_is_applied_output => self.set_rescue_state(false, ""),
            None => {}
        }
    }

    /// One follow-up pass over the readers of each layout measurement a pass changed, so a
    /// property bound to the measurement lays out from it before anything else happens; never two
    /// in a row.
    fn settle_layout(&mut self) {
        let moved = crate::lua::signal::take_layout_changed(self.loader.lua());
        self.layout_follow_up = !moved.is_empty() && !self.layout_follow_up;
        if self.layout_follow_up {
            for id in moved {
                self.dirty.mark_cell(id);
            }
            self.owes_pass = true;
        }
    }

    /// One animation frame (ADR-0145) for the instances in `due`, whose compositor frame callbacks
    /// landed: advances their tweens to `now` and relays them out, without reading `shell.lua` or
    /// any signal. Returns the instance ids it advanced, so the caller repaints those surfaces and
    /// no others. A tree that settles owes its geometry readers one pass. Changed text truncation
    /// updates its readers even while a layout tween is running.
    pub fn tick_animations(&mut self, due: &[String], now: std::time::Instant) -> Vec<String> {
        let instances = self.instances.iter().filter(|instance| due.contains(&instance.instance_id));
        let ticked = self.scene.tick(instances, &self.shaping, self.loader.lua(), now);
        // A windowed list the tick left short of its viewport builds again, as after a pass.
        for cell in self.scene.read_by_lua(self.dirty.take_quiet()) {
            self.dirty.mark_cell(cell);
            self.owes_pass = true;
        }
        self.mark_layout_readers();
        ticked
    }
}

/// Folds a pass's outcome (`None` for any pass that applied) into `run`, logging what
/// [`fold_failure`] owes.
fn log_re_resolve(run: &mut Option<(String, u32)>, failure: Option<String>) {
    for line in fold_failure(run, failure) {
        error!("layout pass failed, keeping each failed surface's last applied tree: {line}");
    }
}

/// Folds one pass's outcome (`None` for success) into `run`, the last logged failure and its
/// unlogged repeats. Returns the lines owed to the log: the ended run's repeat count, then a new
/// failure.
fn fold_failure(run: &mut Option<(String, u32)>, failure: Option<String>) -> Vec<String> {
    if let (Some((last, repeats)), Some(failure)) = (run.as_mut(), failure.as_ref())
        && last == failure
    {
        *repeats += 1;
        return Vec::new();
    }
    let ended = std::mem::replace(run, failure.clone().map(|failure| (failure, 0)));
    let ended = ended.filter(|(_, repeats)| *repeats > 0).map(|(last, repeats)| format!("{last} (repeats: {repeats})"));
    ended.into_iter().chain(failure).collect()
}

/// `MANTLE_DUMP_LAYOUT=<instance id>` (e.g. `bar@eDP-1`) prints each visible node's kind,
/// rect, and text after every pass. Off unless asked. It answers which node has the wrong geometry
/// in a live session, including layouts the test harness did not build (a card at a live output's
/// scale with the Supervisor's current feed).
fn dump_layout_if_asked(scene: &Scene) {
    let Ok(wanted) = std::env::var("MANTLE_DUMP_LAYOUT") else { return };
    let Some(surface) = scene.surface(&wanted) else { return };
    fn walk(node: &crate::layout::ResolvedNode, depth: usize, out: &mut String) {
        if !node.visible {
            return;
        }
        let text = node
            .properties
            .get("content")
            .map(|value| format!(" {}", crate::layout::node::preview_for_error(value)))
            .unwrap_or_default();
        out.push_str(&format!("{}{} {:?}{text}\n", "  ".repeat(depth), node.kind, node.rect));
        for child in &node.children {
            walk(child, depth + 1, out);
        }
    }
    let mut out = format!("layout dump: {wanted}\n");
    walk(surface, 0, &mut out);
    debug!(2; "{out}");
}

/// Starts capabilities named by applied `textfield` `secure_submit`s (ADR-0070 decision 5), so a
/// password prompt registers its agent even if nothing reads the member. The sender deduplicates.
/// Reports `CanLock` from the same walk (ADR-0385).
///
/// Called from every successful apply, `re_resolve_if_dirty` included, so a `textfield` a pushed
/// value reveals registers its agent on the re-resolve that reveals it rather than waiting for the
/// next reevaluation.
///
/// ponytail: one tree walk per instance per re-resolve, at capability-push cadence.
/// `CommandSender::start_capability` dedupes, so a repeat costs one set lookup and no frame.
/// Upgrade: an accumulated roster, if the walk itself ever shows up.
fn start_secure_submit_capabilities(scene: &Scene, instances: &[SurfaceInstance], commands: &CommandSender) {
    let mut can_lock = false;
    for instance in instances {
        let Some(tree) = scene.surface(&instance.instance_id) else { continue };
        for target in crate::layout::secure_submit::secure_submit_targets(tree) {
            commands.start_capability(&target.capability);
        }
        can_lock |= tree.kind == "lock" && crate::layout::secure_submit::tree_can_authenticate(tree);
    }
    commands.set_can_lock(can_lock);
}

/// Diagnostic geometry after `scene.apply`. Iterates *instances*, not declarations: one declaration
/// can produce several sizes.
fn log_applied_surfaces(scene: &Scene, instances: &[SurfaceInstance]) {
    dump_layout_if_asked(scene);
    for instance in instances {
        match scene.surface(&instance.instance_id) {
            Some(r) => debug!(
                2; "layout resolved: surface {:?} on {:?} kind={} rect={:?} visible={} children={} properties={}",
                instance.instance_id,
                instance.output,
                r.kind,
                r.rect,
                r.visible,
                r.children.len(),
                r.properties.len()
            ),
            None => {
                warn!("layout resolved but surface {:?} is absent from the applied scene", instance.instance_id)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{client_for, instances_for, push, queued_starts, reload, rescue_state, run_startup};
    use super::super::*;

    #[test]
    fn startup_promotes_states_declared_in_per_output_children() {
        let (_dir, _, mut client, _) = client_for(
            r#"return panel { id = "bar", layer = "top", child = function(output)
                return rect { width = state("w_" .. output, 1), height = 10 }
            end }"#,
        );

        assert!(run_startup(&mut client));
        lua::signal::write_state(
            client.loader.lua(),
            &shared::SetState { name: "w_TEST".into(), write: shared::StateWrite::Set(2.into()) },
        )
        .unwrap();
    }

    /// ADR-0070 decision 5: polkit has no roster entry or `mantle.polkit`, so only a
    /// `secure_submit` naming it can request the authentication agent.
    #[test]
    fn a_secure_submit_target_starts_the_capability_it_names() {
        let (_dir, _, mut client, mut outbound_rx) = client_for(
            r#"return panel { id = "prompt", layer = "top", child = textfield {
                   secure_submit = { capability = "polkit", action = "authenticate" } } }"#,
        );

        client.run_startup_evaluation().unwrap();
        client.set_instances(instances_for(&["prompt"]));
        assert!(client.apply_instances());

        assert!(queued_starts(&mut outbound_rx).contains(&"polkit".to_string()));
    }

    /// The other half of ADR-0070 decision 5: a field a pushed value reveals must register its
    /// agent on the re-resolve that reveals it. `re_resolve_if_dirty` never reads `shell.lua`, so
    /// waiting for the next reevaluation left a revealed prompt with no agent behind it.
    #[test]
    fn a_secure_submit_revealed_by_a_pushed_value_starts_its_capability_on_that_re_resolve() {
        let (_dir, _, mut client, mut outbound_rx) = client_for(
            r#"
            return panel { id = "prompt", layer = "top", child = row { children = computed({mantle.network}, function(ssid)
                if ssid then
                    return { textfield { secure_submit = { capability = "polkit", action = "authenticate" } } }
                end
                return {}
            end) } }
            "#,
        );
        run_startup(&mut client);
        assert!(
            !queued_starts(&mut outbound_rx).contains(&"polkit".to_string()),
            "nothing declares the field yet, so nothing has named polkit"
        );

        push(&client, "network", 1, serde_json::json!("home"));
        assert!(client.re_resolve_if_dirty(), "the push must have re-resolved");

        assert!(
            client.scene.surface("prompt@TEST").unwrap().children[0].children.len() == 1,
            "the re-resolve must have revealed the field"
        );
        assert!(
            queued_starts(&mut outbound_rx).contains(&"polkit".to_string()),
            "the re-resolve that revealed the field must start the capability it names"
        );
    }

    /// The Supervisor locks on sleep only while this is `true` (ADR-0385), so a reload that drops
    /// the lock surface must say so. The first answer and changes are sent.
    #[test]
    fn can_lock_follows_the_applied_lock_surface_and_is_sent_on_change() {
        let can_lock = |outbound_rx: &mut tokio::sync::mpsc::UnboundedReceiver<shared::RendererFrame>| {
            std::iter::from_fn(|| outbound_rx.try_recv().ok())
                .filter_map(|frame| match frame {
                    shared::RendererFrame::CanLock(can_lock) => Some(can_lock),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let lock = r#"return lock { id = "screen", child = textfield {
            secure_submit = { capability = "lock", action = "authenticate" } } }"#;
        let (_dir, _, mut client, mut outbound_rx) = client_for(r#"return panel { id = "bar", layer = "top" }"#);
        assert!(run_startup(&mut client));
        assert_eq!(can_lock(&mut outbound_rx), [false], "a replacement's Supervisor waits for the first answer");
        let (_dir, _, mut client, mut outbound_rx) = client_for(r#"error("broken")"#);
        // As `wayland::run` does: it applies after a failed evaluation too.
        assert!(client.run_startup_evaluation().is_none() && !client.apply_instances());
        assert_eq!(can_lock(&mut outbound_rx), [false], "a config that fails to evaluate answers too");
        let (_dir, _, mut client, mut outbound_rx) =
            client_for(r#"return panel { id = "bar", layer = "top", child = column { children = mantle.workspace } }"#);
        push(&client, "workspace", 1, serde_json::json!("not a list"));
        assert!(!run_startup(&mut client));
        assert_eq!(can_lock(&mut outbound_rx), [false], "and one that fails to apply");
        let (_dir, path, mut client, mut outbound_rx) = client_for(lock);
        assert!(run_startup(&mut client));
        assert_eq!(can_lock(&mut outbound_rx), [true]);

        assert!(reload(&mut client, &path, lock));
        assert!(can_lock(&mut outbound_rx).is_empty(), "an unchanged answer is not resent");
        let field_only = r#"return panel { id = "bar", layer = "top", child = textfield {
            secure_submit = { capability = "lock", action = "authenticate" } } }"#;
        assert!(reload(&mut client, &path, field_only));
        assert_eq!(can_lock(&mut outbound_rx), [false], "a lock's field outside a lock cannot lock");
    }

    /// A boot apply failure is `applied_output`'s own, so the first pass that applies clears it.
    #[test]
    fn a_boot_apply_failure_clears_when_a_re_resolve_applies() {
        let (_dir, _, mut client, _outbound_rx) =
            client_for(r#"return panel { id = "bar", layer = "top", child = column { children = mantle.workspace } }"#);
        push(&client, "workspace", 1, serde_json::json!("not a list"));
        assert!(!run_startup(&mut client));
        assert!(rescue_state(&client.loader).0);

        push(&client, "workspace", 2, serde_json::json!([]));
        assert!(client.re_resolve_if_dirty());
        assert_eq!(rescue_state(&client.loader), (false, String::new()));
    }

    /// A reload that evaluates but fails to apply is in rescue until a reload applies; a pass over
    /// the prior scene says nothing about the new file.
    #[test]
    fn a_reload_apply_failure_stays_in_rescue_until_a_reload_applies() {
        let (_dir, path, mut client, _outbound_rx) = client_for(r#"return panel { id = "bar", layer = "top" }"#);
        push(&client, "workspace", 1, serde_json::json!("not a boolean"));
        assert!(run_startup(&mut client));

        std::fs::write(&path, r#"return panel { id = "bar", layer = "top", visible = mantle.workspace }"#).unwrap();
        assert!(client.reevaluate());
        assert!(!client.handle_apply_pending());
        assert!(rescue_state(&client.loader).0, "an evaluation that fails to apply must reach rescue");

        client.dirty.mark();
        assert!(client.re_resolve_if_dirty());
        assert!(rescue_state(&client.loader).0, "a pass over the prior scene must not clear it");

        std::fs::write(&path, r#"return panel { id = "bar", layer = "top" }"#).unwrap();
        assert!(client.reevaluate() && client.handle_apply_pending());
        assert_eq!(rescue_state(&client.loader), (false, String::new()));
    }

    /// Evaluation success alone is not the truth: the banner clears only when the scene takes it.
    #[test]
    fn an_evaluation_rescue_survives_re_resolves_and_clears_on_an_applied_reload() {
        let (_dir, path, mut client, _outbound_rx) = client_for(
            r#"w = state("w", 1)
            return panel { id = "bar", layer = "top", child = rect { width = w, height = 1 } }"#,
        );
        assert!(run_startup(&mut client));

        std::fs::write(&path, "this is not lua").unwrap();
        assert!(!client.reevaluate());
        client.loader.lua().load("w:set(2)").exec().unwrap();
        assert!(client.re_resolve_if_dirty());
        assert!(rescue_state(&client.loader).0, "the file is still broken");

        std::fs::write(&path, r#"return panel { id = "bar", layer = "top" }"#).unwrap();
        assert!(client.reevaluate());
        assert!(rescue_state(&client.loader).0, "not cleared before the apply");
        assert!(client.handle_apply_pending());
        assert_eq!(rescue_state(&client.loader), (false, String::new()));
    }

    #[test]
    fn handle_apply_pending_reconciles_the_pending_evaluation_into_the_scene() {
        let (_dir, path, mut client, _outbound_rx) = client_for(r#"return panel { id = "bar", layer = "top" }"#);
        let (output, specs) = evaluate_and_specs(&client.loader, &path).unwrap();
        client.set_instances(instances_for(&["bar"]));
        client.state.pending = Some((output, specs));

        client.handle_apply_pending();

        assert!(client.scene.surface("bar@TEST").is_some());
        assert!(client.state.pending.is_none());
        assert_eq!(client.state.applied_specs.len(), 1);
        // The poll loop repaints only when `re_resolve_if_dirty` reports change.
        assert!(client.dirty.take(), "an applied in-place reload must mark the scene dirty");
    }

    // ADR-0044 decision 2: a `StateSnapshot` dirties the scene; dirty re-resolve uses the last
    // applied evaluation without `shell.lua`. `workspace` is outside `shared::Capability::ALL`, so
    // push it before `run_startup_evaluation` for a bare (not `:get()`) reference to evaluate.

    #[test]
    fn re_resolve_if_dirty_applies_a_push_without_rereading_shell_lua_clears_the_flag_and_a_second_call_does_no_work() {
        let (_dir, path, mut client, _outbound_rx) =
            client_for(r#"return panel { id = "bar", layer = "top", visible = mantle.workspace }"#);
        push(&client, "workspace", 1, serde_json::json!(true));
        run_startup(&mut client);
        // Break the file: re-resolve must read the retained tree's live signal, never disk.
        std::fs::write(&path, "this is not lua").unwrap();
        push(&client, "workspace", 2, serde_json::json!(false));

        client.re_resolve_if_dirty();
        assert!(!client.scene.surface("bar@TEST").unwrap().visible, "the first re-resolve must apply the pushed value");
        assert_eq!(rescue_state(&client.loader), (false, String::new()), "shell.lua was never re-read");
        assert!(!client.dirty.take(), "re_resolve_if_dirty must clear the flag it consumed");

        // Replace `applied_output` directly, bypassing the dirtying push path, with `visible = true`:
        // a true no-op leaves the scene as the first resolve left it.
        std::fs::write(&path, r#"return panel { id = "bar", layer = "top", visible = true }"#).unwrap();
        let (poisoned_output, _) = evaluate_and_specs(&client.loader, &path).unwrap();
        client.state.applied_output = Some(poisoned_output);

        client.re_resolve_if_dirty();
        assert!(
            !client.scene.surface("bar@TEST").unwrap().visible,
            "with nothing pushed since, a second re-resolve must do no work at all, even though a different applied_output is now in place"
        );
    }

    #[test]
    fn re_resolve_if_dirty_narrows_to_targeted_instances() {
        let (_dir, _, mut client, _outbound_rx) = client_for(
            r#"
            q = state("q", false)
            return {
                panel { id = "bar", layer = "top" },
                panel { id = "modal", layer = "top", visible = q },
            }
            "#,
        );
        run_startup(&mut client);
        assert_eq!(client.take_last_resolved(), None);

        client.loader.lua().load("q:set(true)").exec().unwrap();

        assert!(client.re_resolve_if_dirty());
        assert_eq!(client.take_last_resolved(), Some(vec!["modal@TEST".to_string()]));
    }

    /// ADR-0147 amendment: the follow-up a moved rect earns re-resolves the instances that read
    /// it, not the scene, and a follow-up nobody reads leaves the next move its own.
    #[test]
    fn a_moved_geometry_re_resolves_only_its_readers() {
        let (_dir, _, mut client, _outbound_rx) = client_for(
            r#"
            g = geometry("card")
            w = state("w", 30)
            return {
                panel { id = "bar", layer = "top", child = rect { width = w, height = 20, geometry = g } },
                panel { id = "reader", layer = "top", child = rect { width = g:map(function(r) return r.width end), height = 1 } },
                panel { id = "other", layer = "top" },
            }
            "#,
        );
        assert!(run_startup(&mut client));

        assert!(!client.re_resolve_if_dirty(), "the reader, laid out after the card, mapped its first measurement");

        client.loader.lua().load("w:set(40)").exec().unwrap();
        assert!(client.re_resolve_if_dirty());
        assert_eq!(client.take_last_resolved(), Some(vec!["bar@TEST".to_string()]));
        assert!(client.next_wake_deadline().is_some(), "the follow-up must not wait for an unrelated wake");
        assert!(client.re_resolve_if_dirty(), "a later move earns its own follow-up");
        assert_eq!(client.take_last_resolved(), Some(vec!["reader@TEST".to_string()]));
        let reader = client.scene.surface("reader@TEST").unwrap();
        assert_eq!(reader.children[0].rect.width, 40.0, "the reader laid out from the moved rect");
        assert!(client.next_wake_deadline().is_none(), "nothing is owed once the readers caught up");
    }

    #[test]
    fn failed_pass_and_admit_veto_restore_geometry_and_transitive_computeds_without_spurious_follow_up() {
        let base_src = |bar_width: &str, extra: &str| {
            format!(
                r#"
                g = geometry("card")
                w = state("w", 30)
                s = state("s", 5)
                trig = state("trig", 1)
                armed = state("armed", false)
                c1 = g:map(function(r) return r.width end)
                c2 = computed({{ c1 }}, function(v) return v * 2 end)
                unrel = computed({{ s }}, function(v) return v + 1 end)
                return {{
                    panel {{ id = "bar", layer = "top", child = rect {{ width = {bar_width}, height = w, geometry = g }} }},
                    panel {{ id = "fail_mid", layer = "top", opacity = armed:map(function(a) if a then error("boom") else return 1.0 end end) }},
                    panel {{ id = "reader", layer = "top", child = rect {{ width = c2, height = trig }} }},
                    panel {{ id = "other", layer = "top", child = rect {{ width = unrel, height = 1 {extra} }} }},
                }}
                "#
            )
        };
        let (_dir, path, mut client, _outbound_rx) = client_for(&base_src("w", ""));
        assert!(run_startup(&mut client));
        assert!(!client.re_resolve_if_dirty());
        assert!(client.next_wake_deadline().is_none());
        let cell_of = |lua: &mlua::Lua, name: &str| {
            let _memo = lua::signal::EvaluationMemo::enter(lua);
            let f = lua::signal::ComputedFrame::enter(lua);
            let _ = lua.load(format!("return {name}:get()")).eval::<mlua::Value>();
            f.finish()[0]
        };
        let (c1_id, c2_id) = {
            let lua = client.loader.lua();
            (cell_of(lua, "c1"), cell_of(lua, "c2"))
        };

        // Part 1: Settle `g` to 35 cleanly, then update `w` (`g = 99`) and `trig = 2` (so `reader`
        // resolves `c1`/`c2` in the same pass after `bar`) before `admit` vetoes: `c1`/`c2` stamps
        // and outputs must roll back.
        client.loader.lua().load("w:set(35)").exec().unwrap();
        while client.re_resolve_if_dirty() {}
        let pre_veto = lua::signal::write_clock(client.loader.lua());
        client.holds_session_lock = true;
        client.loader.lua().load("w:set(99) trig:set(2)").exec().unwrap();
        assert!(!client.re_resolve_if_dirty(), "missing lock surface vetoes the pass");
        assert_eq!(client.loader.lua().load("return g:get().width").eval::<f32>().unwrap(), 35.0);
        assert!(!lua::signal::written_since(pre_veto, &[c1_id, c2_id]), "vetoed pass must not leave computed writes");
        {
            let lua = client.loader.lua();
            let _memo = lua::signal::EvaluationMemo::resume(lua);
            let (v1, v2): (f32, f32) = lua.load("return c1:get(), c2:get()").eval().unwrap();
            assert_eq!((v1, v2), (35.0, 70.0), "vetoed pass must revert computed outputs");
        }
        lua::signal::EvaluationMemo::forget_carried(client.loader.lua());
        client.holds_session_lock = false;
        client.loader.lua().load("w:set(35) trig:set(1)").exec().unwrap();
        while client.re_resolve_if_dirty() {}

        // Part 1b: Veto while `layout_follow_up == true` (`table.carried` stays live across failure):
        // carried memo must not serve discarded `99.0` geometry.
        client.loader.lua().load("w:set(36)").exec().unwrap();
        assert!(client.re_resolve_if_dirty());
        assert!(client.layout_follow_up);
        client.holds_session_lock = true;
        client.loader.lua().load("w:set(99) armed:set(true)").exec().unwrap();
        assert!(!client.re_resolve_if_dirty(), "missing lock surface vetoes the follow-up pass");
        assert_eq!(client.loader.lua().load("return g:get().width").eval::<f32>().unwrap(), 36.0);
        {
            let lua = client.loader.lua();
            let _memo = lua::signal::EvaluationMemo::resume(lua);
            let (v1, v2): (f32, f32) = lua.load("return c1:get(), c2:get()").eval().unwrap();
            assert_eq!((v1, v2), (36.0, 72.0), "carried memo must not serve discarded geometry");
        }
        lua::signal::EvaluationMemo::forget_carried(client.loader.lua());
        client.holds_session_lock = false;
        client.loader.lua().load("w:set(35) armed:set(false)").exec().unwrap();
        while client.re_resolve_if_dirty() {}

        // Part 2: Atomic reload failure after `bar` publishes `g = 99` and `reader` evaluates `c1`/`c2`,
        // alongside an unrelated `s:set(7)` read by `other` before `other` fails validation.
        client.loader.lua().load("s:set(7)").exec().unwrap();
        assert!(!reload(&mut client, &path, &base_src("99", ", opacity = 5")));
        assert_eq!(client.loader.lua().load("return g:get().width").eval::<f32>().unwrap(), 35.0);
        assert!(client.next_wake_deadline().is_none(), "no spurious follow-up scheduled after rollback");
        assert!(!client.re_resolve_if_dirty());
        {
            let lua = client.loader.lua();
            let _memo = lua::signal::EvaluationMemo::resume(lua);
            let (v1, v2, vu): (f32, f32, f32) = lua.load("return c1:get(), c2:get(), unrel:get()").eval().unwrap();
            assert_eq!((v1, v2), (35.0, 70.0), "discarded geometry must not linger in transitive computeds");
            assert_eq!(vu, 8.0, "unrelated writes evaluated during the pass stay intact");
        }
        lua::signal::EvaluationMemo::forget_carried(client.loader.lua());

        // Part 3: Normal follow-up still works once a subsequent pass succeeds.
        client.loader.lua().load("w:set(40)").exec().unwrap();
        assert!(client.re_resolve_if_dirty());
        assert!(client.re_resolve_if_dirty());
        assert_eq!(client.scene.surface("reader@TEST").unwrap().children[0].rect.width, 80.0);
        assert!(!client.re_resolve_if_dirty());
    }

    #[test]
    fn changed_elision_re_resolves_its_readers_without_re_resolving_the_writer() {
        let (_dir, _, mut client, _) = client_for(
            r#"cut = elided("body")
            w = state("w", 40)
            return {
                panel { id = "writer", layer = "top", child = text { width = w,
                    content = "A label too long for its box", elide = "end", elided = cut } },
                panel { id = "reader", layer = "top", visible = cut },
                panel { id = "other", layer = "top" },
            }"#,
        );
        assert!(run_startup(&mut client));
        assert!(client.re_resolve_if_dirty());
        assert_eq!(client.take_last_resolved(), Some(vec!["reader@TEST".to_string()]));
        assert!(client.scene.surface("reader@TEST").unwrap().visible);
        assert!(!client.re_resolve_if_dirty(), "an unchanged measurement schedules no work");
        client.loader.lua().load("w:set(500)").exec().unwrap();
        assert!(client.re_resolve_if_dirty());
        assert_eq!(client.take_last_resolved(), Some(vec!["writer@TEST".to_string()]));
        assert!(client.re_resolve_if_dirty());
        assert_eq!(client.take_last_resolved(), Some(vec!["reader@TEST".to_string()]));
        assert!(!client.scene.surface("reader@TEST").unwrap().visible);
        assert!(!client.re_resolve_if_dirty());
    }

    #[test]
    fn elision_that_changes_its_own_width_gets_only_one_follow_up() {
        let (_dir, _, mut client, _) = client_for(
            r#"local cut = elided("body")
            return panel { id = "bar", layer = "top", child = text {
                width = cut:map(function(v) return v and 500 or 40 end),
                content = "A label too long for its box", elide = "end", elided = cut
            } }"#,
        );
        assert!(run_startup(&mut client));
        assert!(client.re_resolve_if_dirty());
        assert_eq!(client.scene.surface("bar@TEST").unwrap().children[0].rect.width, 500.0);
        assert!(!client.re_resolve_if_dirty(), "the measurement cannot start a second follow-up");
    }

    #[test]
    fn elision_changes_during_a_width_tween_update_readers_and_clear_on_removal() {
        let (_dir, _, mut client, _) = client_for(
            r#"cut = elided("body")
            w = state("w", 40)
            return {
                panel { id = "writer", layer = "top", child = text { width = w,
                    animate = { width = { duration = 100, easing = "linear" } },
                    content = "A label too long for its box", elide = "end", elided = cut } },
                panel { id = "reader", layer = "top", visible = cut },
            }"#,
        );
        assert!(run_startup(&mut client));
        assert!(client.re_resolve_if_dirty());
        client.loader.lua().load("w:set(500)").exec().unwrap();
        assert!(client.re_resolve_if_dirty());
        let started = client.scene.surface("writer@TEST").unwrap().children[0].tweens[0].started;
        client.tick_animations(&["writer@TEST".into()], started + std::time::Duration::from_millis(90));
        assert!(client.next_wake_deadline().is_some(), "a tick's moved measurement owes its readers a pass now");
        assert!(client.re_resolve_if_dirty(), "readers update before the animation settles");
        assert!(!client.scene.surface("reader@TEST").unwrap().visible);
        client.loader.lua().load("w:set(40)").exec().unwrap();
        assert!(client.re_resolve_if_dirty());
        client.tick_animations(&["writer@TEST".into()], started + std::time::Duration::from_secs(1));
        assert!(client.re_resolve_if_dirty());
        assert!(client.scene.surface("reader@TEST").unwrap().visible);
        client.forget_surface("writer@TEST");
        assert!(client.re_resolve_if_dirty(), "removing the last writer clears the signal");
        assert!(!client.scene.surface("reader@TEST").unwrap().visible);
    }

    /// The loop's own path for a hover-held pill: a `delay` under two computeds lets go on the turn
    /// it comes due.
    #[test]
    fn a_lingering_width_collapses_on_the_turn_its_delay_comes_due() {
        let (_dir, _, mut client, _outbound_rx) = client_for(
            r#"
            h = state("h", false)
            local linger = computed({ h, delay(h, 150) }, function(now, was) return now == true or was == true end)
            local expanded = computed({ linger, state("held", false) }, function(o, held) return o or held end)
            local probe = computed({ h, linger, expanded }, function(_, _, e) return e end)
            local function cell(shown)
                return row { width = computed({ expanded, shown }, function(o, k) return (o or k) and 34 or 0 end),
                    height = 20, opacity = computed({ expanded, shown }, function(o, k) return (o or k) and 1 or 0 end),
                    animate = { width = 100, opacity = 100 } }
            end
            return { panel { id = "bar", layer = "top", child = row { children = {
                row { spacing = probe:map(function(o) return o and 7 or 0 end), animate = { spacing = 100 },
                    children = { cell(state("s1", false)), cell(state("s2", true)) } } } } } }
            "#,
        );
        assert!(run_startup(&mut client));
        let widths = |client: &RendererClient| -> Vec<f32> {
            client.scene.surface("bar@TEST").unwrap().children[0].children[0]
                .children
                .iter()
                .map(|c| c.rect.width)
                .collect()
        };
        let mut now = std::time::Instant::now();
        let turn = |client: &mut RendererClient, at: std::time::Instant| {
            client.loader.lua().set_app_data(crate::lua::timer::SimClock(at));
            client.wake_due_signals();
            client.re_resolve_if_dirty();
            client.tick_animations(&["bar@TEST".to_string()], at + std::time::Duration::from_secs(1));
            client.re_resolve_if_dirty();
        };
        client.loader.lua().load("h:set(true)").exec().unwrap();
        turn(&mut client, now);
        now += std::time::Duration::from_millis(200);
        turn(&mut client, now);
        assert_eq!(widths(&client), [34.0, 34.0]);
        client.loader.lua().load("h:set(false)").exec().unwrap();
        turn(&mut client, now);
        assert_eq!(widths(&client), [34.0, 34.0], "the delay holds it open");
        now += std::time::Duration::from_millis(200);
        turn(&mut client, now);
        assert_eq!(widths(&client), [0.0, 34.0], "and lets go on the turn it comes due");
    }

    /// A computed first run after a write its own pass made changes as of that write, so a
    /// surface resolved earlier in the pass, which read the old value, still resolves again.
    #[test]
    fn a_computed_changed_by_a_mid_pass_write_reaches_the_surfaces_resolved_before_it() {
        let (_dir, _, mut client, _outbound_rx) = client_for(
            r#"
            wide = state("wide", false)
            local g = geometry("g")
            local x = computed({ g }, function(r) return r and r.width or 0 end)
            return {
                panel { id = "early", layer = "top", child = row { children = { row { width = x, height = 5 } } } },
                panel { id = "src", layer = "top", child = row { children = {
                    row { geometry = g, width = wide:map(function(w) return w and 50 or 10 end), height = 5 } } } },
                panel { id = "late", layer = "top", child = row { children = {
                    row { width = computed({ g, x, wide }, function(_, v, w) return w and v + 1 or v end), height = 5 } } } },
            }
            "#,
        );
        assert!(run_startup(&mut client));
        let width = |client: &RendererClient, id: &str| {
            client.scene.surface(&format!("{id}@TEST")).unwrap().children[0].children[0].rect.width
        };
        for _ in 0..4 {
            client.re_resolve_if_dirty();
        }
        assert_eq!((width(&client, "early"), width(&client, "late")), (10.0, 10.0));

        client.loader.lua().load("wide:set(true)").exec().unwrap();
        for _ in 0..4 {
            client.re_resolve_if_dirty();
        }
        assert_eq!((width(&client, "early"), width(&client, "late")), (50.0, 51.0));
    }

    /// A failure logs once per run of the same text; the run's repeat count lands when it
    /// changes or clears, so a failure retried on every push cannot flood the log.
    #[test]
    fn a_repeated_failure_logs_once_and_reports_its_repeats_when_it_ends() {
        let mut run = None;
        let mut fold = |failure: Option<&str>| super::fold_failure(&mut run, failure.map(str::to_string));

        assert_eq!(fold(Some("a")), ["a"]);
        assert!(fold(Some("a")).is_empty());
        assert!(fold(Some("a")).is_empty());
        assert_eq!(fold(Some("b")), ["a (repeats: 2)", "b"]);
        assert!(fold(None).is_empty(), "a failure that never repeated owes no count");
        assert_eq!(fold(Some("b")), ["b"], "a success ends the run, so the same text logs again");
        assert!(fold(Some("b")).is_empty());
        assert_eq!(fold(None), ["b (repeats: 1)"]);
    }

    /// A failed pass owes no retry on its own: the loop also wakes for pointer motion and frame
    /// callbacks, and none of them can change what failed. The next change retries.
    #[test]
    fn a_failed_pass_waits_for_a_change_before_it_retries() {
        let (_dir, _, mut client, _outbound_rx) = client_for(
            r#"
            armed = state("armed", false)
            return panel { id = "bar", layer = "top", child = text { content = "m",
                opacity = computed({armed}, function(a) if a then error("broken") else return 1.0 end end) } }
            "#,
        );
        assert!(run_startup(&mut client));

        client.loader.lua().load("armed:set(true)").exec().unwrap();
        assert!(!client.re_resolve_if_dirty(), "a raising getter must fail the pass");
        // The rescue write the failure made is a change of its own; it earns one retry.
        client.re_resolve_if_dirty();
        assert!(!client.dirty.take(), "a failed pass must not re-dirty the scene");

        client.loader.lua().load("armed:set(false)").exec().unwrap();
        assert!(client.re_resolve_if_dirty(), "the next change must retry the whole scene");
        assert_eq!(rescue_state(&client.loader), (false, String::new()));
    }

    /// Any applied pass ends the run, so the same failure after it logs again rather than
    /// counting as a repeat of one the scene has since recovered from.
    #[test]
    fn an_applied_startup_pass_ends_a_re_resolve_failure_run() {
        let (_dir, _, mut client, _outbound_rx) = client_for(
            r#"
            armed = state("armed", false)
            return panel { id = "bar", layer = "top", child = text { content = "m",
                opacity = computed({armed}, function(a) if a then error("broken") else return 1.0 end end) } }
            "#,
        );
        assert!(run_startup(&mut client));
        client.loader.lua().load("armed:set(true)").exec().unwrap();
        assert!(!client.re_resolve_if_dirty());
        assert!(client.re_resolve_failure.is_some());

        client.loader.lua().load("armed:set(false)").exec().unwrap();
        assert!(client.apply_instances());

        assert!(client.re_resolve_failure.is_none());
    }

    #[test]
    fn failed_narrowed_pass_does_not_freeze_retained_readers() {
        let (_dir, _, mut client, _outbound_rx) = client_for(
            r#"
            q = state("q", true)
            armed = state("armed", false)
            local modal_opacity = computed({armed}, function(a)
                if a then error("broken") else return 1.0 end
            end)
            return {
                panel { id = "bar", layer = "top", visible = q },
                panel { id = "modal", layer = "top", child = text { content = "m", opacity = modal_opacity } },
            }
            "#,
        );
        run_startup(&mut client);
        assert!(client.scene.surface("bar@TEST").unwrap().visible);

        // Fail modal resolution.
        client.loader.lua().load("armed:set(true)").exec().unwrap();
        assert!(!client.re_resolve_if_dirty(), "pass with a raising getter must fail");
        assert!(client.scene.surface("bar@TEST").unwrap().visible, "retained tree preserved");

        // Disarm failure.
        client.loader.lua().load("armed:set(false)").exec().unwrap();
        assert!(client.re_resolve_if_dirty(), "recovery pass must succeed");

        // Mutate q: bar must still be tracked and resolve to false.
        client.loader.lua().load("q:set(false)").exec().unwrap();
        assert!(client.re_resolve_if_dirty());
        assert_eq!(client.take_last_resolved(), Some(vec!["bar@TEST".to_string()]));
        assert!(!client.scene.surface("bar@TEST").unwrap().visible);
    }

    /// One broken getter froze every surface, the rescue banner included, until it was fixed.
    #[test]
    fn a_broken_surface_keeps_its_prior_tree_while_the_others_and_the_banner_update() {
        let (_dir, _, mut client, _outbound_rx) = client_for(
            r#"
            q = state("q", true)
            armed = state("armed", false)
            return {
                panel { id = "bar", layer = "top", visible = q },
                panel { id = "menu", layer = "top", child = column { children = {
                    rect { height = 1, width = q:map(function(v) return v and 10 or 20 end) },
                    text { content = "m", opacity = armed:map(function(a) return a and error("broken") or 1.0 end) },
                } } },
                panel { id = "banner", layer = "top",
                    visible = mantle.rescue:map(function(r) return r ~= nil and r.is_rescue end) },
            }
            "#,
        );
        assert!(run_startup(&mut client));
        assert!(!client.scene.surface("banner@TEST").unwrap().visible);

        client.loader.lua().load("armed:set(true)").exec().unwrap();
        assert!(!client.re_resolve_if_dirty(), "the narrowed pass held only the broken menu");
        assert!(client.re_resolve_if_dirty(), "the rescue write's pass applies the other surfaces");
        assert!(client.scene.surface("banner@TEST").unwrap().visible, "the banner shows the failure");

        client.loader.lua().load("q:set(false)").exec().unwrap();
        assert!(client.re_resolve_if_dirty());
        assert!(!client.scene.surface("bar@TEST").unwrap().visible, "an unbroken surface keeps updating");
        let menu_rect =
            |client: &RendererClient| client.scene.surface("menu@TEST").unwrap().children[0].children[0].rect;
        assert_eq!(menu_rect(&client).width, 10.0, "the broken one keeps its prior tree");
        assert!(rescue_state(&client.loader).0);

        client.loader.lua().load("armed:set(false)").exec().unwrap();
        assert!(client.re_resolve_if_dirty());
        assert_eq!(menu_rect(&client).width, 20.0, "fixed, it catches up");
        assert_eq!(rescue_state(&client.loader), (false, String::new()));
    }

    /// A bad value drops for its default and the rest of its surface applies: it froze the whole
    /// surface, a sibling's text and handlers included.
    #[test]
    fn a_bad_value_applies_its_default_while_its_siblings_update_and_rescue_holds() {
        let (_dir, _, mut client, _outbound_rx) = client_for(
            r#"
            op = state("op", 0.5)
            label = state("label", "a")
            clicked = state("clicked", "")
            return {
                panel { id = "menu", layer = "top", child = column { children = {
                    text { content = "m", opacity = op },
                    text { content = label, on_click = label:map(function(l)
                        return function() clicked:set(l) end
                    end) },
                } } },
                panel { id = "banner", layer = "top",
                    visible = mantle.rescue:map(function(r) return r ~= nil and r.is_rescue end) },
            }
            "#,
        );
        assert!(run_startup(&mut client));
        let menu = |client: &RendererClient| client.scene.surface("menu@TEST").unwrap().children[0].clone();
        let lua = client.loader.lua().clone();

        lua.load(r#"op:set(2) label:set("b")"#).exec().unwrap();
        assert!(client.re_resolve_if_dirty(), "the pass applies");
        let column = menu(&client);
        assert_eq!(column.children[0].opacity, 1.0, "the bad node draws at the default");
        let on_click = crate::layout::node::fields::pointer::on_click.read(&column.children[1].properties);
        on_click.unwrap().expect("the sibling's handler").call::<()>(()).unwrap();
        assert_eq!(lua.load("return clicked:get()").eval::<String>().unwrap(), "b", "and it is the new one");
        let (is_rescue, error_log) = rescue_state(&client.loader);
        assert!(is_rescue && error_log.contains("`opacity`") && error_log.contains(" 2"), "{error_log}");
        assert!(client.re_resolve_if_dirty(), "the rescue write's pass");
        assert!(client.scene.surface("banner@TEST").unwrap().visible, "the banner shows it");

        lua.load(r#"label:set("c")"#).exec().unwrap();
        assert!(client.re_resolve_if_dirty());
        assert!(rescue_state(&client.loader).0, "an unrelated pass still reports the standing value");

        lua.load("op:set(0.25)").exec().unwrap();
        assert!(client.re_resolve_if_dirty());
        assert_eq!(menu(&client).children[0].opacity, 0.25);
        assert_eq!(rescue_state(&client.loader), (false, String::new()), "fixed, rescue clears");
    }

    #[test]
    fn a_push_runs_a_computed_body_once_and_a_clean_one_does_not_and_neither_leaks_the_memo() {
        for (payload, resolves, runs, case) in [
            (
                serde_json::json!({ "connected": true }),
                true,
                Some(1),
                "the body runs exactly once across take_scope and the layout pass",
            ),
            (serde_json::Value::Null, false, None, "unmodified state does not re-resolve"),
        ] {
            let (_dir, _, mut client, _) = client_for(
                r#"
                runs = 0
                local sig = computed({mantle.network}, function(net)
                    runs = runs + 1
                    return net.connected and "online" or "offline"
                end)
                return panel { id = "status", layer = "top", child = text { content = sig } }
                "#,
            );
            run_startup(&mut client);
            assert_eq!(
                client.loader.lua().globals().get::<i64>("runs").unwrap(),
                0,
                "the pre-push nil never reaches the body"
            );

            push(&client, "network", 1, payload);

            assert_eq!(client.re_resolve_if_dirty(), resolves, "{case}");
            if let Some(runs) = runs {
                assert_eq!(client.loader.lua().globals().get::<i64>("runs").unwrap(), runs, "{case}");
            }
            let table = client.loader.lua().app_data_ref::<crate::lua::signal::MemoTable>().unwrap();
            assert!(table.map.is_empty(), "{case}: memo map must be empty after re-resolve");
            assert_eq!(table.depth, 0, "{case}: memo depth must be 0 after re-resolve");
            assert!(table.carried.is_none(), "{case}: no follow-up is owed, so nothing is carried");
        }
    }

    /// A computed whose text moves a `geometry` read in its own surface: the follow-up pass
    /// re-resolves that surface, and the computed, none of its inputs written, must not run again.
    #[test]
    fn a_layout_follow_up_does_not_run_an_unchanged_computed_again() {
        let (_dir, _, mut client, _) = client_for(
            r#"
            runs = 0
            s = state("s", "a")
            local g = geometry("label")
            c = computed({ s }, function(v) runs = runs + 1 return v end)
            return panel { id = "bar", layer = "top", child = row { children = {
                text { content = c:map(function(v) return "[" .. v .. "]" end), geometry = g },
                rect { height = c:map(function(v) return #v end),
                    width = g:map(function(r) return r and r.width or 0 end) },
            } } }
            "#,
        );
        assert!(run_startup(&mut client));
        while client.re_resolve_if_dirty() {}
        let lua = client.loader.lua().clone();
        lua.load(r#"runs = 0 s:set("abcdef")"#).exec().unwrap();
        let mut passes = 0;
        while client.re_resolve_if_dirty() {
            passes += 1;
        }
        let row = &client.scene.surface("bar@TEST").unwrap().children[0];
        assert_eq!(row.children[1].rect.width, row.children[0].rect.width, "the reader saw the moved label");
        assert_eq!((passes, lua.globals().get::<i64>("runs").unwrap()), (2, 1), "a follow-up pass, one run");

        // A write, and a read that runs the computed again, between a pass and its follow-up.
        lua.load(r#"s:set("abcdefghij")"#).exec().unwrap();
        assert!(client.re_resolve_if_dirty());
        lua.load(r#"s:set("xyz") assert(c:get() == "xyz")"#).exec().unwrap();
        while client.re_resolve_if_dirty() {}
        let row = &client.scene.surface("bar@TEST").unwrap().children[0];
        assert_eq!(row.children[1].rect.height, 3.0, "the follow-up read the new value, not the carried one");
    }

    /// A 200-row windowed list whose height reads `h`, grown from 100 to 400 over two passes;
    /// `animate` is spliced into the list.
    fn grown_windowed_list(animate: &str) -> (tempfile::TempDir, RendererClient) {
        let (dir, _, mut client, _rx) = client_for(&format!(
            r#"
            h = state("h", 100)
            local rows = {{}}
            for i = 1, 200 do rows[i] = "r" .. i end
            return panel {{ id = "bar", layer = "top", child = column {{ children = {{
                list {{ width = 50, height = h, scroll = scroll("s"), items = rows, {animate}
                    key = function(k) return k end, each = function() return rect {{ height = 20 }} end }},
            }} }} }}
            "#
        ));
        assert!(run_startup(&mut client));
        client.loader.lua().load("h:set(101)").exec().unwrap();
        assert!(client.re_resolve_if_dirty());
        client.loader.lua().load("h:set(400)").exec().unwrap();
        assert!(client.re_resolve_if_dirty());
        (dir, client)
    }

    /// How far down the windowed list's built rows reach.
    fn built(client: &RendererClient) -> f32 {
        let list = &client.scene.surface("bar@TEST").unwrap().children[0].children[0];
        list.children.last().map_or(0.0, |row| row.rect.y + row.rect.height)
    }

    /// ADR-0374: a windowed list whose viewport outgrew its window builds again in the same turn.
    #[test]
    fn a_windowed_list_short_of_a_grown_viewport_builds_again_in_the_same_turn() {
        let (_dir, client) = grown_windowed_list("");
        assert!((400.0..4000.0).contains(&built(&client)), "windowed, and built to {}", built(&client));
    }

    /// The same hint when a tween, not a pass, grows the viewport: the next pass builds the rows.
    #[test]
    fn a_windowed_list_a_tween_outgrew_builds_again_on_the_next_pass() {
        let (_dir, mut client) =
            grown_windowed_list(r#"animate = { height = { duration = 100, easing = "linear" } },"#);
        let started = client.scene.surface("bar@TEST").unwrap().children[0].children[0].tweens[0].started;
        client.tick_animations(&["bar@TEST".into()], started + std::time::Duration::from_millis(200));
        assert!(client.next_wake_deadline().is_some(), "the short window owes a pass");
        while client.re_resolve_if_dirty() {}
        assert!((400.0..4000.0).contains(&built(&client)), "windowed, and built to {}", built(&client));
    }

    /// A wheel past either end: the pass clamps the offset after the getter read the wheel's value,
    /// so the getter re-resolves in the same call and lays out from the offset on screen.
    #[test]
    fn a_getter_reads_the_clamped_scroll_offset_in_the_same_turn() {
        let (_dir, _, mut client, _rx) = client_for(
            r#"
            s = scroll("s")
            runs = 0
            local tiles = {}
            for i = 1, 6 do tiles[i] = rect { width = 50, height = 20 } end
            return panel { id = "bar", layer = "top", child = column { children = {
                row { width = 100, height = 20, scroll = s, children = tiles },
                rect { height = 1, width = s:map(function(o) runs = runs + 1 return o + 1 end) },
                rect { height = 1, width = s:map(function(o) return o + 1 end):map(function(w) return w * 2 end) },
            } } }
            "#,
        );
        assert!(run_startup(&mut client));
        let signal = crate::lua::signal::from_userdata(&client.loader.lua().globals().get("s").unwrap()).unwrap();
        let readout =
            |client: &RendererClient| client.scene.surface("bar@TEST").unwrap().children[0].children[1].rect.width;
        let runs = |client: &RendererClient| client.loader.lua().globals().get::<i64>("runs").unwrap();

        // Two wheel frames in one turn: one pass, one evaluation.
        let before = runs(&client);
        for asked in [30.0, 60.0] {
            assert_eq!(client.scroll_in_place(&signal, asked), None, "a getter reads the offset");
            signal.scroll_handle().unwrap().set_changed(mlua::Value::Number(asked.into()));
        }
        assert!(client.re_resolve_if_dirty());
        assert_eq!((runs(&client) - before, readout(&client)), (1, 61.0));

        for (asked, used) in [(900.0, 200.0), (-40.0, 0.0)] {
            signal.scroll_handle().unwrap().set_changed(mlua::Value::Number(asked));
            assert!(client.re_resolve_if_dirty());
            assert_eq!(signal.scroll_offset(), Some(used as f32), "300 px of tiles in a 100 px row");
            let chained = client.scene.surface("bar@TEST").unwrap().children[0].children[2].rect.width;
            assert_eq!(chained, (used as f32 + 1.0) * 2.0, "a map of the map follows too");
            assert_eq!(readout(&client), used as f32 + 1.0, "the getter saw {used}, not {asked}");
            assert!(!client.re_resolve_if_dirty(), "nothing is left for the next turn");
        }
    }
}
