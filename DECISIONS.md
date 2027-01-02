# Decisions

Historical decisions, not current API documentation. Entries may describe proposals, deferred work
or behavior superseded later. Current contracts live in the [docs](docs/introduction.md); open work
lives in [roadmap](docs/roadmap.md). Entries cite pages that have since moved (`lua-api.md`,
`services.md`); read them as history.

Entry and internal decision numbers are permanent because code cites both. Keep the choice,
constraints, rejected alternatives and amendments when shortening an entry. Add new decisions
sequentially; do not rewrite an old decision to match later implementation.

Early phase numbers and spec section references belong to the historical documents.

## 0001. Reload strategy splits on topology change

Config edits use two reload paths. A value change, anything not touching a top-level `surface`
node's set, layer, anchor, or monitor, resets and reruns the Lua VM in place. It creates no new
process or generation ID bump. A topology change uses the full generation swap: candidate spawn,
presentation evidence, promote, and reap.

Rejected: one generation-swap path for every edit. Each save would pay Wayland rebinding and a
multi-output presentation-feedback round trip, causing the stutter the swap protocol avoids.

Rejected: one long-lived Wayland connection reconciled against a rebuilt scene tree, matching
Quickshell's per-reload `QQmlEngine` and stable-id-matched `Reloadable` protocol, which lets
components reuse their native handle across the rebuild. QML's tracing GC
can abandon and reclaim the old object graph. Rust cannot safely reuse native surface or texture
handles while reconciling two trees without unsafe code, `Rc<RefCell<>>` panics, or manual arena and
generation tagging. A process boundary makes killing the process one kernel-guaranteed free. The
in-place path is safe because it drops the whole `mlua::Lua` VM atomically via RAII and never
reconciles live native objects. Supervisor state held for a generation, such as idle-threshold
registrations, still needs separate cleanup (ADR-0006).

Superseded in part by ADR-0044: the VM is not reset.

## 0002. Wallpaper surface skips transitions on reload and queues overlapping sets

The wallpaper surface (ADR-0007) paints its current texture directly on candidate first-frame and
in-place reload, without a shader transition. Transitions respond only to a live `wallpaper:set()`
call. A second call queues its target until the current transition finishes. It does not interrupt
the shader or overwrite its texture. The transition's second texture buffer exists only for its
duration.

This follows Quickshell `AnimatedWallpaper.qml`: `Component.onCompleted` sets the image source
without a shader, the transition `Loader` exists only while a transition runs, and
`changeWallpaper()` queues through `pendingUrl`.

Amendment (ADR-0055): wallpaper is now an `image` node on a config-declared `Background` panel and
paints a new texture directly without transition. That is this ADR's first-frame and reload branch.
The transition branch is unbuilt and remains specified: the engine has no animation model, shader,
or second buffer for the queue to arbitrate. ADR-0055 decision 1 retracts `wallpaper:set()` as a
capability call; references above mean config writing to the `state()` signal bound to
`image.source`.

## 0003. Authority transfers per output, not per process

`services.md` § 14's all-display presentation barrier is replaced by
per-(`generation`, output) authority. Each output moves to the candidate when its own presentation
evidence arrives, without waiting for siblings. The Supervisor reaps a generation at zero owned
outputs, immediately or minutes later if one output sleeps.

A sleeping DPMS-off or slow output would otherwise stall every promotion, or force a deadline that
either leaks the old generation or blind-promotes an unproven candidate, reintroducing the black
frame the generation swap prevents. This matches `surface` with `monitor = "All"`, which already
binds one `wl_surface` per output.

Rejected: whole-process authority with a deadline that force-promotes every output. A dead
candidate, detected by SIGCHLD before any output promotes, aborts the whole candidate. A slow output
on a live candidate waits indefinitely if needed; its null-buffer is already staged.

## 0004. Revision is tracked per capability, fed by inbound state pushes

The Renderer's IPC receive loop keeps one revision per capability and increments it for every inbound
`StateSnapshot` (`shared::StateSnapshot { revision, payload }`), whether Lua reads that signal or
not. A write envelope reads that counter for its existing capability-scoped `expected_revision`
field. There is one counter per capability, not per signal, and no new wire format.

Writes take bare values (`audio:set_volume(vol)`), not `Signal` handles, so `expected_revision` cannot
be read from the write arguments as `generation_id` is carried by the mlua wrapper.

Rejected: stamping a per-capability "last observed revision" table on `Signal:get()`. A zero-argument
write such as `audio:toggle_mute()` may have no `:get()` in its callback, making freshness depend on
an unrelated read elsewhere in the frame.

Quickshell and Noctalia have no comparable optimistic write concurrency because each has one active
writer per capability. Obelisk needs it while generations N and N+1 both retain write paths during a
swap.

Amendment, ADR-0305: Commands no longer stamp a snapshot revision; the wire field remains zero for
an older Supervisor that may respawn a new Renderer after package replacement.

## 0005. Secure textfield submit targets a capability action, never Lua

Typed characters in a `mask_character`-bearing `textfield` never enter Lua. `textfield` gets
`secure_submit = { capability, action }`. With both properties, `on_submit` has no argument and the
Renderer's IPC layer attaches the native input buffer to that capability/action envelope server-side.
With `mask_character` but no `secure_submit`, Lua cannot read the value. The buffer is zeroed after
the IPC send, not only by `Drop`, because panic or early-return timing cannot protect a plaintext
password. This follows Noctalia.

The reference lock screen needs `on_submit = function(text) ... end`, and Wi-Fi password entry needs
the same secret-input primitive. Quickshell's PAM binding `PamContext::respond(const QString&)` passes
the password to QML as a plain string. Noctalia avoids a scriptable callback by using a fixed native
lock widget. Making the primitive non-scriptable does not fit Obelisk, where Lua must author the
Wi-Fi password field.

Amendment (ADR-0009): the original decision protected only the Lua boundary and never told the
compositor or IME the field is sensitive. A `mask_character`-bearing `textfield` also sets
`purpose = password` and the sensitive-data hint on its `zwp_text_input_v3` object, using
`wp-text-input-v3`'s `content_type` purpose/hint fields. A well-behaved IME then skips logging,
autocorrect, and clipboard-history capture, in addition to the Lua boundary.

## 0006. In-place reload explicitly resets Supervisor-held registrations

Before an in-place reload, the Renderer sends one IPC message: capability `"renderer"`, action
`"reset_registrations"`. The Supervisor drops every registration for that `generation_id`; the
fresh top-level run rebuilds them. Both sides use unconditional clear then rebuild, with no
dedup-by-key.

ADR-0001 resets the Lua VM and reruns `shell.lua`, reissuing every `idle:register_threshold(...)`.
Those registrations live in the Supervisor, so a VM reset cannot remove them. A second register
looks new and leaks duplicate `ext_idle_notification_v1` listeners on every value-change reload.

Quickshell's `IdleMonitor` extends `PostReloadHook`; a fresh object and its destructor tear down the
listener. Noctalia's `IdleManager::reload(config)` calls `clearBehaviors()` before rebuilding. Those
solutions work because registration and reload share a process; neither crosses this boundary.

## 0007. Wallpaper gets its own Background-layer surface

The two static surfaces for `main_bar` (`Top`) and `overlay_canvas` (`Overlay`) gain a third,
`wallpaper_layer`, on the `Background` layer, non-exclusive, one per monitor. It is separate from
the UI surfaces. See the Wallpaper surface term in `CONTEXT.md` and ADR-0002.

Rejected: painting wallpaper in `overlay_canvas`, which spans the whole screen. `Overlay` is above
every application window in wlr-layer-shell stacking by protocol definition, not by z-order the
shell controls. Wallpaper there covers the desktop, and an input region cannot fix paint order.

Amendment (ADR-0038): the paint-order argument and `Background` surface remain. `shell.lua`, not a
Rust-owned role, declares it. Read "a third static surface" as "a third surface in the default
config".

Amendment (ADR-0055): no `wallpaper` capability or wallpaper-specific Rust code exists. A
`Background` panel containing an `image` node is the whole feature; the layer choice survives.

## 0008. Depend on smithay-client-toolkit instead of hand-dispatching Wayland protocols

The renderer directly depends on `smithay-client-toolkit` (SCTK) and uses `wlr_layer`,
`presentation_time`, `session_lock`, `foreign_toplevel_list`, `output`, and `seat` instead of
hand-rolling registry binding, layer-shell creation, and presentation-feedback dispatch.

SCTK's `Smithay/client-toolkit` source shows `src/shell/wlr_layer` wrapping
`zwlr_layer_shell_v1`/`zwlr_layer_surface_v1`; `src/presentation_time.rs` wrapping
`wp_presentation`/`wp_presentation_feedback` with typed `feedback()`; `src/session_lock` wrapping
`ext_session_lock_v1`; `src/foreign_toplevel_list.rs` and `src/output.rs` covering active-window
and output tracking; and `src/seat` bundling keyboard/pointer handling with `xkbcommon`. It covers
nearly every Renderer Wayland protocol and is maintained with `wayland-client`.

Raw `wayland-protocols` remains for `wp-text-input-v3`, the `textfield` IME binding, because SCTK
does not wrap it. This follows the project rule to use an installed dependency rather than rebuild
on the same lower-level crate.

## 0009. Text-input service owns text-input-v3, textfield nodes never touch the protocol

The renderer has one `TextInputService` bound to the seat. It owns `Dispatch<ZwpTextInputV3, D>` and
the raw event sequence; scene nodes never see the protocol.

`textfield` (`lua-api.md` § 5.2) maps to `wp-text-input-v3`. No maintained crate wraps it beyond
`wayland-protocols` raw generated bindings gated behind `unstable`. Following Noctalia's
`src/wayland/text_input_service.h` and `src/ui/text_input_client.h`, each node implements the
`TextInputClient` shape: it reports surrounding text, cursor, purpose, and sensitive/hidden state,
and receives a batched diff (`commitText`, `preeditText`, delete-before/after lengths), not raw
keystrokes. Only a diff handles IME composition such as CJK input. `on_change` fires from the diff,
effectively on the protocol's `done` event.

This composes with SCTK (ADR-0008) on one event loop. SCTK's `calloop` feature drives one
`wayland_client::EventQueue`; the top-level state implements `Dispatch<T, D>` for delegated SCTK
types through `delegate_*!` macros. Hand-written `Dispatch<ZwpTextInputV3, D>` for
`TextInputService` uses the same struct and queue, and
`zwp_text_input_manager_v3::get_text_input(seat)` uses SCTK's `wl_seat`.

`lua-api.md` § 5.2 is corrected accordingly.

## 0010. Supervisor owns idle-notify and lock authority, with its own Wayland connection

The Supervisor has its own Wayland connection for `ext_idle_notifier_v1` and `ext_session_lock_v1`,
separate from the Renderer.

The session-lock half is superseded by ADR-0042; the idle-notify half stands. `ext-session-lock-v1`
keeps a session locked when its client dies, and hides non-lock surfaces, so an `overlay_canvas` lock
UI would be invisible while locked. Lock surfaces cannot cross processes. ADR-0042 therefore has the
Renderer hold and paint the lock, while the Supervisor remains the durable authority.

`ext_session_lock_v1` and `ext_session_lock_surface_v1` belong to the connection that created them.
The Supervisor uses SCTK's `session_lock` module for lock handling and hand-dispatches
`ext_idle_notifier_v1` through raw `wayland-protocols`, which has no SCTK wrapper. On lock it commits
a minimal fallback surface: a solid-color `wl_shm` buffer with a pre-rasterized "locked" indicator,
without a GLES3/EGL context. The process holding "is the screen locked" must be durable enough that
a Renderer crash never drops coverage, even for one frame. The Renderer paints the full Lua-styled UI
while alive; the Supervisor fallback is authoritative and repaints immediately if that surface drops.

The Supervisor owns anything a Renderer crash or reload cannot interrupt, such as authority handles
and data-stream backends, never presentation.

Rejected: Renderer-owned session-lock authority with a rare crash window. A GPU-driver or Lua VM
crash that fails open across a security boundary is a bug.

## 0011. Renderer loads GL function pointers via glow, not the `gl` crate

The renderer directly depends on `glow` for GLES3 function-pointer loading, not `gl`. It targets
`EGL_OPENGL_ES3_BIT`/GLES3 contexts. The `gl` crate (`brendanzab/gl-rs`, published as `gl`) hardcodes
`Registry::new(Api::Gl, (4, 5), Profile::Core, ...)` in `build.rs` and has no feature flag for
`Api::Gles2`/`Api::Gles3`, so it cannot generate GLES3 bindings.

`femtovg` already pulls `glow` transitively and builds its OpenGL backend from a `glow::Context`.
`glow` loads pointers through any `get_proc_address`-shaped closure and supports desktop GL, GLES,
and WebGL. The renderer therefore depends on it directly and loads it through
`khronos_egl::Instance::get_proc_address` after context creation. `gl` is removed from
`renderer/Cargo.toml`.

## 0012. FemtoVG's glyph atlas is used as-is, not bridged from cosmic-text's shaper

cosmic-text's async shaping wrapper and FemtoVG's glyph atlas remain separate. FemtoVG 0.26.0's
`GlyphAtlas::render_atlas` in `femtovg/src/text.rs` is `pub(crate)` and accepts only its own
`PositionedGlyph`s, produced by `rustybuzz`/`swash` through `Font`/`FontFaceRef` and
`Canvas::add_font_mem`, `fill_text`, and `measure_text`. There is no public entry point for
cosmic-text glyphs. Its private fixed `TEXTURE_SIZE = 512` grows by adding 512x512 pages, not one
configurable 2048x2048 texture.

Decision: keep cosmic-text's `ShapingHandle` in `renderer/src/text/shaping.rs` and FemtoVG's atlas
in `renderer/src/text/atlas.rs` separate for this milestone. `ShapingHandle` is an off-thread
measurement/shaping primitive for a future layout engine. FemtoVG's `Canvas`/`TextPainter` owns GPU
rasterization, its internal shaper, and atlas. `ShapingHandle::default_font_bytes()` lets both use
the same font, found once off-thread through cosmic-text's `fontdb`, without sharing shaping.

Rejected: bridge shaped runs through `draw_glyph_commands`/`GlyphDrawCommands`. That would duplicate
FemtoVG's UV and kerning bookkeeping.

Rejected for now: a hand-rolled 2048x2048 atlas using `create_image_empty`/`update_image` and
cosmic-text/swash bitmaps in an image-pattern fill. No scene-graph `Text` node exists to drive
eviction; revisit when a `Text`/`Icon` node needs cross-surface sharing or working-set eviction.

Amended by 0211: femtovg 0.27's public `fill_glyph_run` is that entry point, and paint now draws
cosmic-text's glyphs through it.

## 0013. Polkit agent registration uses zbus_polkit for the Authority proxy, hand-writes the AuthenticationAgent side

`supervisor/src/dbus/polkit.rs` uses `zbus_polkit` for the polkit `Authority` proxy and hand-writes
the `AuthenticationAgent` interface polkitd calls.

The wire method is
`org.freedesktop.PolicyKit1.Authority.RegisterAuthenticationAgent`,
`(subject: (sa{sv}), locale: s, object_path: s) -> ()`, at
`/org/freedesktop/PolicyKit1/Authority` on `org.freedesktop.PolicyKit1`, verified against
`src/polkit/polkitauthority.c` and `data/org.freedesktop.PolicyKit1.Authority.xml`.
`RegisterAuthenticationAgentWithOptions` exists but is unused. `Subject` supports `unix-session`
(`session-id: s`), `unix-process` (`pid: u`, `start-time: t`), and `system-bus-name` (`name: s`).
The callback `org.freedesktop.PolicyKit1.AuthenticationAgent` requires
`BeginAuthentication(action_id: s, message: s, icon_name: s, details: a{ss}, cookie: s,
identities: a(sa{sv})) -> ()` and `CancelAuthentication(cookie: s) -> ()`.

`zbus_polkit` (MIT, `dbus2` org) supplies an `Authority` `#[zbus::proxy]` and matching `Subject`/
`Identity`; its register/unregister signatures match the wire signature. It is pinned at
`zbus_polkit = "5.0.0"` with `zbus = "5.19.0"`, `default-features = false`, and `features =
["tokio"]`. No maintained MIT/Apache crate covers `AuthenticationAgent`, so it uses
`#[zbus::interface(name = "org.freedesktop.PolicyKit1.AuthenticationAgent")]`.

`current_session_subject()` uses `$XDG_SESSION_ID` and `unix-session`, not this process's pid and
`unix-process`, because `pam_systemd` sets it for every real session. Resolving a pid through logind
is the upgrade path if a logind client is later needed. zbus 5.x changed `#[dbus_interface]` to
`#[zbus::interface]`; the test module uses the latter.

Rejected: `zbus-polkit-agent`. Its GPL-3.0-or-later license conflicts with the workspace's
MIT/Apache-2.0 dependencies for a handful of lines.

## 0014. SecureBuffer uses the zeroize crate, not secrecy

`shared::SecureBuffer` in `shared/src/secure_buffer.rs` wraps `Vec<u8>` with
`#[derive(Zeroize, ZeroizeOnDrop)]`, not `secrecy`.

ADR-0005 requires explicit zeroing after the one sanctioned read, serializing into an IPC envelope,
with `Drop` as the panic/early-return backup. `secrecy`'s `SecretBox<T>`/`SecretString` zeroize on
`Drop` but expose no live-value zeroing method; `zeroize` provides `.zeroize()` and `ZeroizeOnDrop`.
`push_str` appends one edit diff's UTF-8 bytes, not per-keystroke, matching ADR-0009, and
`expose_secret()` is the one sanctioned read. The caller invokes `.zeroize()` after crossing IPC.

The type lives in `shared` because the secret originates in the Renderer (`textfield` keystrokes)
and is read in the Supervisor (PAM); neither constructs or consumes one yet (ADR-0015).

`Vec<u8>::zeroize()` scrubs initialized elements and spare capacity. `.clear()` would leave plaintext
on the heap. Growth via `Vec::extend_from_slice` could copy old bytes to a new allocation, leaving
the old block unsanitized and unreachable by later `.zeroize()` or `Drop`. `push_str` therefore grows
itself: allocate, copy, zeroize the old Vec, then drop it.

## 0015. Polkit's PAM conversation and textfield/IPC wiring are deferred, not built

The end-to-end path is deferred: a privileged action triggers a request, the Supervisor sends
challenge metadata over IPC to a Lua dialog, `secure_submit` accepts the result, and a PAM
conversation answers polkitd. No PAM crate exists in the dependency tree; real `pam_conv` prompting
and `AuthenticationAgentResponse2` are separate from the D-Bus handshake. The `textfield` node and
Unix socket server also do not yet exist, so ADR-0005's envelope attachment has no endpoints.

`supervisor/src/dbus/polkit.rs` has a real dispatchable `AuthenticationAgent::begin_authentication`,
wired in `supervisor::main` to the live session bus. It forwards `BeginAuthenticationCall` over an
`mpsc` channel; `main()` drains it with `eprintln!` until the event loop can push it to the Renderer.
`cancel_authentication` only dispatches. `shared::SecureBuffer` (ADR-0014) is built and tested but
has no `textfield` writer or PAM reader.

Upgrade path: (a) the Unix socket server and event loop replace `eprintln!`; (b) the scene graph's
`textfield` and `secure_submit` (ADR-0005) fill a `SecureBuffer` and return it; (c) a PAM crate,
likely `pam-client` or hand-rolled FFI against `libpam` (unresearched), implements the conversation
and calls `zbus_polkit`'s `Authority::authentication_agent_response2`.

Not built: PAM conversation driving and `textfield`/IPC envelope attachment. This does not contradict
ADR-0005 or ADR-0009, which specify the target shape.

## 0016. Per-app audio stream PID uses `application.process.id`, not `sec.pid`

`sec.pid` (`PW_KEY_SEC_PID`, wire name `pipewire.sec.pid`) belongs to the `Client`, not the stream
`Node`; through `pipewire-pulse` it reports the shim's pid for most PulseAudio-API apps. `node.client-id`
is not a PipeWire property; the real node-to-client link is `client.id`. `application.process.id`
(`PW_KEY_APP_PROCESS_ID`) is set on the stream node by native and PulseAudio-compat clients and
matched the real owning process in every checked case against `pw-dump` and `/proc/{pid}/comm`.

For a `pipewire-pulse` stream it is absent from the first `global` event, then arrives as a `PROPS`
change on the node's `info` event. `supervisor/src/audio/mixer.rs` `on_global` filters only
`media.class`, binds the node, and parses `media.class` plus `application.process.id` in the bound
node's `info` callback, which runs on bind and later property pushes. No `Client` bind or `client.id`
lookup is needed.

Amendment: native clients set it on their `Client` only, so a node without it takes the pid and binary of
the `Client` its `client.id` names, if that pid equals the kernel's `pipewire.sec.pid`.

## 0017. `audio.apps` push to Lua is deferred, not built

Phase 6 has a dispatchable PipeWire registry listener for per-app streams, but no Lua push: the IPC
socket and Lua VM do not exist, the same gap as ADR-0015.

`supervisor/src/audio/mixer.rs::run` sends each `Vec<AppStream>` snapshot over an unbounded `mpsc`;
`supervisor::main` drains it via `tokio::select!` and logs it with `eprintln!`.

Not built: `audio:set_app_volume`, `audio:set_app_muted`, master `audio.volume`/`audio.muted`,
default sink/source routing, or BlueZ codec control. `AppStream` has no `volume`/`muted` because
nothing populates them.

Since built: the socket, Lua VM, and audio push as a real signal in ADR-0022. Phase 11's minimal
end-to-end slice uses the mixer's data as its first payload. ADR-0037 generalizes it to per-capability
push.

## 0018. Process-group spawn/reap primitives land without `process.run`, a registry, or the swap orchestrator

Phase 7 ships only the two low-level primitives requested. `process.run`'s Lua binding, a process
registry, stdout/stderr streaming, and the generation swap orchestrator are deferred because
their interfaces are not yet defined, as in ADR-0015 and ADR-0017.

1. **`spawn_group_leader(cmd, args) -> io::Result<Child>`.** Spawns an independent process-group
   leader with Tokio's safe `process_group(0)` builder, not the spec's `unsafe { .pre_exec(setpgid)
   }`.
   `0` uses the child's pid as PGID, confirmed in vendored tokio 1.53.1, so no `unsafe` is needed.
2. **`reap_process_group(child, grace) -> io::Result<ReapOutcome>`.** Sends `SIGTERM` to the group
   with `nix::sys::signal::killpg`, waits caller-supplied `grace: Duration` (`DEFAULT_REAP_GRACE`
   names the eventual caller's value, not the spec's hardcoded 100ms), then sends `SIGKILL` to the
   whole process group if needed.
   `ReapOutcome::ExitedCleanly`/`Escalated` exposes the decision.

Both are `#[allow(dead_code)]` in `main.rs`, not runtime-wired. Real OS tests cover a pgid differing
from the test process, clean `SIGTERM` reap, escalation of a `SIGTERM`-ignoring child, and a
backgrounded grandchild in the same group.

Since built: `process.run`'s Lua binding and a process registry in ADR-0026. ADR-0025 first calls
`reap_process_group` from the swap orchestrator.

Amended: the post-`SIGKILL` wait has its own 2s ceiling instead of `grace`. SIGKILL cannot be
ignored, yet at load 200 a killed process outran 100ms and was reported unreapable.

## 0019. Generation swap control-socket transport and Lua AST evaluation are deferred, not built

Phase 8 ships generation swap ordering and gating only, not the surrounding `services.md` § 14
system. These items are deferred for the same reason as ADR-0015/0017/0018: no consumer or
transport exists yet to build against. They are the Unix control-socket wire, Lua AST evaluation,
Renderer null-buffer commit and `wp_presentation_feedback`, NetworkManager/BlueZ state hydration,
true per-(`generation`, output) evidence fan-out (ADR-0003), `services.md` § 14.3 swap messages
(input deselection on N and the promotion signal to N+1), `reload.rs` wiring into `main.rs`, and the
`inotify` config-watch trigger.

1. **Real process lifecycle.** `run_swap` calls `process::spawn_group_leader` during Overlapping
   Spawn and `process::reap_process_group` after evidence verification and on every Candidate
   failure.
2. **`CandidateLink`, the IPC-boundary trait.** Its four `services.md` § 14.2-14.3 operations are
   `push_state_snapshot` (state hydration), `recv_ready_signal` (null-buffer staging),
   `send_activate_draw` (activate draw), and `recv_presentation_evidence` (evidence verification).
   It reuses `shared::StateSnapshot` for hydration, but not `shared::CommandEnvelope` for
   `ActivateDraw`: `lua-api.md` § 7 defines that envelope as a generation-guarded
   Renderer-to-Supervisor Lua write, while activation is a Supervisor-issued nonce, so it carries a
   plain `u64`.
3. **Failure semantics.** Any failure before presentation evidence is verified, including a
   `CandidateLink` error or ready/evidence deadline, aborts the Candidate and leaves generation N
   untouched and authoritative. N is reaped only after evidence verification.

Fake `CandidateLink` tests cover immediate and delayed success, hung calls, link errors, and real
short-lived child processes for both generations. Ten tests cover full success, N remaining alive
mid-verification, a hang at each four handshake steps with the correct `Stage`, and `/proc`
confirmation that an aborted Candidate's process group was reaped.

`reload.rs` only orchestrates generation swaps, not ADR-0001's in-place reload. Since built: the
production `SocketCandidateLink` and control-socket transport in ADR-0025; real `shell.lua`
evaluation from ADR-0023; and a production caller through ADR-0024's Watcher.

## 0020. Control-socket transport ships without dispatch, swap wiring, or `process.run` streaming

Phase 9 builds Unix control-socket framing and connection identity, but defers everything after a
frame arrives: the `lua-api.md` § 3.2 command table of ~30 writes, still forwarded to an
aggregated `eprintln!` channel; ADR-0019's production `CandidateLink`; `process.run` line streaming,
which is a separate transport concern; handshake deadlines, so an idle client blocks only its own
connection task, not the accept loop; real generation IDs (`renderer/src/socket.rs` reads
`OBELISK_GENERATION_ID`, defaulting to `0`, since nothing yet spawns a Renderer with a real one);
reconnection, backoff, and auth, unnecessary for the local `AF_UNIX` socket restricted by filesystem
permissions.

1. **`shared::framing`.** A transport-agnostic 4-byte big-endian length prefix precedes JSON. It is
   generic over `AsyncRead`/`AsyncWrite`, so `UnixStream` and `tokio::io::duplex` share the tested
   path. `MAX_FRAME_LEN` rejects lengths over 16 MiB before allocation, closing the DoS exposed by a
   `u32` prefix on the socket ADR-0005 uses for secure submissions. `shared::ConnectionHandshake`
   (`{ generation_id: u32 }`) is sent first on every connection.
2. **`supervisor/src/socket.rs`.** Binds `$XDG_RUNTIME_DIR/obelisk-shell.sock`, never `/tmp`
   (world-writable). It removes a stale socket left by an unclean shutdown before binding, otherwise
   `bind` fails with `AddrInUse` on every restart after a crash. It accepts unbounded concurrent
   connections for N and Candidate N+1, and registers each `generation_id` in
   `GenerationRegistry` for `GenerationRegistry::send_to`.
3. **`renderer/src/socket.rs`.** Connects as client on its own OS thread with a dedicated
   current-thread Tokio runtime because the main thread is occupied by `wayland::run()`'s blocking
   dispatch loop. It holds the connection after handshake; reading a payload is later work.

Tests use real I/O: framing over `tokio::io::duplex`; a `UnixListener` under
`tempfile::tempdir()` with two distinct generation IDs; and a real Renderer client whose handshake
decodes correctly.

Since built: command dispatch in ADR-0037, with per-module routing replacing the aggregated log;
production `CandidateLink` and swap wiring in ADR-0025; and `process.run` line streaming in
ADR-0026.
## 0021. Lua loader ships without retained-scene reconciliation or signal memoization

Phase 10 builds an `mlua` VM and loader for `shell.lua` node trees and surface topology. It defers
retained-scene reconciliation (`deserialize_lua_table` makes one shallow `VirtualNode`, never
recursing into `children` or matching by identity), socket write dispatch, `textfield`'s
`secure_submit`/`SecureBuffer`, computed-signal memoization/invalidation, property validation,
`obelisk.*` signals, `list` repeaters, `button` input, and a production `Loader` call in `main.rs`.

1. **The type-marshalling boundary** (`marshal.rs`). `check_number`/`check_integer`/`check_string`
   enforce finite `f64` (rejecting NaN/Inf), `i64`/`u64` in `[-2^53+1, 2^53-1]`, and a 64KB
   `String` cap beyond `mlua`'s automatic mapping.
2. **`Signal`/`computed`** (`signal.rs`). `Direct` is pushed; `Computed` holds a Lua closure and
   dependencies and re-runs on `get()`. `computed(dependencies, fn)` passes current values,
   positionally. The 5ms cap uses `Lua::set_hook`, not `Lua::set_interrupt`, because `mlua`'s
   `luau` feature is unavailable in the `lua54` build. An every-1000-instruction hook errors after
   the budget. Since `Lua::set_hook`/`remove_hook` have one unstacked slot per thread and
   `call_with_cpu_cap` is reentrant, `Lua::app_data` holds deadlines: install on 0->1, remove on
   1->0, check the innermost.
3. **Node constructors and `VirtualNode`** (`nodes.rs`). `rect`/`row`/`column`/`text`/`icon`/
   `button`/`list`/`textfield`/`surface` tag props with `kind` and return the table. The loader
   pulls out `kind` and copies other keys into `properties` as raw `mlua::Value`.
4. **`Loader`.** `Loader::evaluate(source)` requires a top-level `surface` or non-empty array and
   returns `LoadOutput { surfaces: Vec<VirtualNode> }`; topology fields remain in each surface's
   `properties` because deserialization does not recurse.

ADR-0023's layout engine built retained-scene reconciliation; ADR-0022 gives `Loader` a production
call site. ADR-0044 decision 3 rejects memoization: every signal re-resolves on every read.

## 0022. Minimal end-to-end slice ships one ad hoc signal, not the `obelisk.*` tree

Phase 11 wires Phase 9's socket to Phase 10's loader with audio-mixer payloads. It adds
`Signal::new_live` and `SignalKind::Live(Rc<RefCell<Value>>)` beside `Direct`/`Computed`; only
`Live` is overwritable through `LiveSignalHandle::set`. `Rc<RefCell<_>>`, rather than
`Arc<Mutex<_>>`, matches `supervisor/src/audio/mixer.rs`: `Loader` stays on the socket-client
thread with no `Send` bound. `Loader::set_global` and `Loader::to_lua_value` expose registration
and JSON-to-Lua conversion.

`handle_snapshot`/`receive_loop` in `renderer/src/socket.rs` convert each `StateSnapshot` to Lua,
push it into global `audio`, and re-evaluate hardcoded `PROOF_OF_WIRING_SHELL` through
`Loader::evaluate`. Decode failure ends this one-sender loop; the Supervisor's inbound
`CommandEnvelope` loop tolerates bad frames.

Not built: full `obelisk.*` namespacing (only `audio`); `expected_revision`/staleness rejection
(ADR-0004), safe on one ordered Unix-socket connection; generation-ID assignment (both sides
hardcode `0` from shared defaults, no handshake); reconnection (a dropped socket ends the thread,
per ADR-0020); real `shell.lua`; work past `LoadOutput`; capabilities besides `audio::mixer`; or
write dispatch (Renderer -> Supervisor remains push-only).

## 0023. Layout engine ships a stacking model, not a full constraint solver

Phase 12 built `renderer/src/layout/`: validated parsing in `node.rs` and
`resolve_and_reconcile` in `scene.rs`, combining constraint-down, size-up and position-down.

`rect`(with children)/`button`/`surface`(with `child`) resolve children against the full content
box by `align_h`/`align_v`; siblings may overlap. Only `row`/`column` implement intrinsic-size
formulas. Reconciliation matches children by parent-local position and reuses `NodeId` when kinds
match; top-level surfaces use `id`. Removed subtrees tear down child-first into `retiring`. A
`Fill`/`Percent` child of a `Content`-sized `row`/`column` gets a `0.0` axis budget when the
parent's size is unknown, matching CSS.

Rejected: a full two-pass constraint solver because this model covered the required shapes.

Not built: `list`/`textfield`, confirmed `Percent` syntax, live `wl_region` push, real per-output
pixels, GPU resource behind the retained-scene lease, shared `ShapingHandle` (a second duplicated
startup cost), paint pipeline, or recursion-depth limit.

Amended by ADR-0044: `Signal`-valued geometry, originally rejected outright, now resolves at layout
time; a live push marks the scene dirty instead of triggering re-evaluation.

Amended by ADR-0045: positional matching loses identity when a node is inserted above a sibling.
Parent-scoped `id`s pair identified children first; the rest use positions. Deferred `list` support
requires `key`.

Superseded by ADR-0077: taffy owns layout math.

ADR-0143 supersedes the retained-subtree lease bag and child-first teardown contract.

## 0024. In-place reload: the Renderer self-diffs topology, the Supervisor only dispatches

Phase 13 adds a Supervisor-side `inotify` watcher on `~/.config/obelisk/`. After fixed 200ms
(`RELOAD_DEBOUNCE`) debounce, the loader re-evaluates. Renderer returns `Unchanged`,
`TopologyChanged` or `Failed`; Supervisor dispatches.

Renderer owns classification because it has applied and fresh topology; Supervisor owns swap-vs-in-
place dispatch. `ReevaluateRequest { sequence }` goes Supervisor -> Renderer;
`ReevaluateReport::{Unchanged, TopologyChanged, Failed} { sequence, .. }` and
`ApplyPendingReload { sequence }` return Renderer -> Supervisor. Both guard `sequence`: Renderer
applies only matching `ApplyPendingReload`; Supervisor's `answer_unchanged_report` accepts `Unchanged`
only for the latest `Reevaluate`, closing the race where a superseded report could otherwise fire
`reset_registrations`/`ApplyPendingReload` after a newer edit had landed. `TopologyChanged` never
stashes a scene; only a swap may mutate that generation.

`applied_topology` is `Option<Vec<SurfaceTopology>>`: `None` means nothing applied; `Some(vec![])`
is a real zero-surface generation, so failed startup cannot make later fixes look `TopologyChanged`
against empty topology.

The debounce stores an absolute `Option<Instant>` deadline, not relative sleep, so directory events
cannot extend it. Filter `shell.lua` by name; atomic-save editors unlink and recreate its inode.

Rejected: reusing `shared::CommandEnvelope`. `SupervisorFrame`/`RendererFrame` are adjacently
tagged because `CommandEnvelope` carries a Lua-initiated Renderer -> Supervisor write, not an
engine-internal message.

Not built: generation swap on `TopologyChanged` (`run_swap` has no runtime caller, per ADR-0019);
useful `reset_registrations` (called but empty; ADR-0006 requires reset before fresh evaluation,
but this round trip cannot honor that ordering because the reset decision depends on the evaluation's
verdict; it needs the same pending/apply staging the Scene already has once a real registration
capability exists to stage against);
full `obelisk.*` tree (only `rescue`, as in ADR-0022's `audio`); startup fallback;
multi-generation bookkeeping (generation `0`, per ADR-0020); or real `layer`/`anchor`/`monitor`.

## 0025. Swap orchestrator wired with atomic per-candidate promotion, not true per-output streaming

Promotion is atomic per candidate. Evidence is per surface, and every expected surface must report
within one shared timeout. Otherwise the candidate is aborted and no swap occurs. Partial promotion
was rejected because aborting after two of three outputs transferred would black out those outputs.
This implements ADR-0019 item 5 only partially, not ADR-0003's independent timing.

The handshake stages null buffers, sends nonce-bound `ActivateDraw`, then collects
`wp_presentation_feedback`; wrong generation, type or nonce is dropped. Send input deselection,
promotion and reap in that order because the candidate link owns one connection. Timeouts: 2 seconds
readiness, 3 seconds evidence, 100 ms reap grace.

Rejected: hand-written presentation dispatch. SCTK 0.21.1 supplied it; the Renderer only correlates
feedback. Discarded feedback waits for the evidence timeout.

Not built: scene-to-GPU rendering, arbitrary surfaces, input/promotion effects, concurrent handshakes,
immediate failure on discarded feedback, installed binary lookup, or NetworkManager/BlueZ hydration.
The proof uses fixed surfaces and PipeWire or empty state.

Closes ADR-0019 items 1, 3, 6 and 7; item 5 remains partial and item 4 remains open.

## 0026. `process.run`'s Lua binding and piped stream registry ship; `textfield`/PAM stay deferred

Phase 15 implements the Lua process binding and non-blocking stdout/stderr piping, closing
ADR-0018 items 1–2. Textfield and PAM remain deferred; ADR-0027 corrected the dependency claim,
not the scene node or PAM design.

Commands reuse `CommandEnvelope` with capability `process` and actions `run`/`kill`. The Renderer
assigns monotonic IDs and returns a handle before a socket round trip; Loader and dispatch loop
share a thread and queue.

The Supervisor tracks children by generation and command ID without a spawn-registry mutex. Piped
spawning is separate from inherited-stdio spawning because Renderer generations need inherited stdio.
Missing or exited kill targets are no-ops. Superseding a generation reaps children without exit
events to its closed connection.

Callbacks are `out_cb(line, stream)` with `stdout`/`stderr`, and `exit_cb(code)` with integer or nil.
Output and exit use separate wire events. EOF is not process exit; inline waiting could wedge the
Supervisor, so removal is synchronous and waiting/reporting detached. Malformed runs and failed
kills report nil exit codes so callbacks do not leak.

Rejected: the broader claim that the codebase has no shared mutexes. The socket generation registry
already has one; only spawn tracking avoids it.

Not automated: the three-process Supervisor/Renderer/child workflow over a socket.

## 0027. Textfield wire shape: secure submit frame and text-input bridge

This entry proposes the text-input wire shape, not a completed implementation. Ordinary fields were
designed around `zwp_text_input_v3`; masked secure fields use `wl_keyboard` directly.

1. **Correction to ADR-0026.** `wayland-protocols` exposes `text_input::zv3` through its unstable
   feature; the missing pieces were the service and scene node.
2. **Seat binding.** Use one SCTK-bound `wl_seat`; no multi-seat support.
3. **Ordinary submission.** The original proposal named text-input `ACTION_SUBMIT` instead of a
   keyboard listener for IME-correct submission. Neither protocol nor implementation supplies it.
4. **Secret wire shape.** `RendererFrame::SecureSubmit` carries generation, capability, action and
   secret bytes. Generic JSON arguments were rejected because they retain plaintext outside
   `SecureBuffer` zeroization. Zeroize the source after building the frame.
5. **Cross-thread bridge.** The proposed edit diff carries commit/preedit text, delete lengths and
   a submit flag over the Wayland-to-socket channel pattern.

Amendment: secure fields bypass text-input entirely. Without compositor-side IME, no
`commit_string` arrives, and passwords stay out of IME candidate text. Lua cannot read their values;
their submit callback is argument-free.

Not built: `TextInputService`, textfield scene node, seat binding, secure frame dispatch or the
cross-thread channel pair.

## 0028. PAM: nonstick, a re-exec worker subprocess, one-shot protocol

PAM runs in a re-executed worker with one password captured before spawning.

1. **Crate: `nonstick`, not `pam-client`.** `pam-client`'s last release was July 2022;
   `nonstick` provided a maintained programmatic conversation API without terminal I/O. Its
   `OsString` and PAM's C copies cannot be zeroized by the source buffer; construct that copy last
   and zeroize the source. The machine lacked `polkit-1` PAM config; fallback: `login`.
2. **Isolation: re-exec, not fork or a third binary.** PAM modules cannot reliably be cancelled
   without terminating their process. Forking the multithreaded Supervisor risks inheriting locked
   mutexes. Re-exec the Supervisor with `OBELISK_PAM_WORKER=1` before D-Bus/tokio/audio setup; reuse
   process-group spawn/reap helpers.
3. **Protocol: one-shot, not interactive.** Write the captured password once to stdin and close
   the pipe; every PAM prompt receives it. A worker stdout frame distinguishes Success, StartFailed,
   AuthFailed, MaxTries, PamError and OtherError. Interactive relaying was rejected as unnecessary;
   Supervisor/Renderer frame reuse belongs to another protocol.

Still open: parse Polkit identities into the uid/Identity required by
`authentication_agent_response2`.

Not built: worker entry branch, PAM conversation, one-shot framing or identity parsing. Framing was
to reuse shared JSON-frame helpers.

## 0029. NetworkManager: capability-tagged state snapshot and secure connect flow

1. **Capability tagging.** Add a capability name, track revisions per capability, and hydrate its
   Lua signal. Keep payloads generic JSON until typed payloads are needed. Closes ADR-0022 item 1.
2. **D-Bus access.** Choose `rusty_network_manager` over hand-written proxies because it covers the
   interfaces with a compatible zbus dependency, following ADR-0013.
3. **Listener architecture.** Merge D-Bus streams into the async event loop. Unlike PipeWire, no
   callback thread is needed. Spawn scan/connect/forget writes so a hung remote call cannot wedge
   the Supervisor.
4. **Password via secure submit.** Reject the IDL's plaintext password argument. `connect(ssid,
   hidden)` stores one pending intent, followed by native secret submission. Empty means open;
   nonempty populates WPA-PSK. A password field remains necessary for open networks because hidden
   networks do not advertise security flags.
5. **Ethernet toggle.** Disconnect wired devices when disabled; activate existing autoconnect
   profiles when enabled. Missing profile is a no-op; software cannot fabricate link carrier.
6. **Push cadence.** No debounce. Rebuild on every relevant event; coalesce only if measured bursts
   justify it.

Still open: exact state struct, forgetting every matching saved profile rather than only the first,
and scan options, empty by default.

Amended by ADR-0212: item 2 is reversed, and the proxies are hand-written.

## 0030. BlueZ controller: hand-written proxies, Just-Works-only pairing, deferred codec control

1. **Proxy choice.** Reject `bluer` for a second D-Bus stack; reviewed zbus alternatives were
   unmaintained or unreviewed. Hand-write Adapter1, Device1, Battery1, Agent1, AgentManager1 and
   ObjectManager bindings.
2. **Pairing policy.** Register a default `NoInputNoOutput` agent. Reject PIN code, passkey requests
   and PIN display, so legacy PIN-only devices cannot pair. Auto-accept confirmation, passkey
   display
   and authorization because no confirmation UI exists. Cancel/release are no-ops. No PIN/passkey
   UI.
3. **Codec control deferred.** Switching needs PipeWire device profiles and `SPA_PARAM_Profile`,
   not the proposed route parameter. The audio thread lacks an inbound command channel; design it
   under audio ownership, not Bluetooth.
4. **Device tracking.** An object-path-keyed registry follows ObjectManager additions/removals and
   Battery1 changes. Hydrate once, keep a property forwarder per device, and abort it on removal.
   Scan-and-replace cannot represent these lifetimes.
5. **Category from Class, not Icon.** BlueZ Icon may be empty. Map computer, phone, headset,
   headphone and keyboard/mouse from major/minor class bits; combos use keyboard. Unknown and
   other audio/video classes stay generic.
6. **No debounce.** Connection and battery events do not justify it.
7. **Discovery list lifetime.** Clear on start, preserve on stop. No cap for short sessions.
8. **One adapter.** Use the first found; config has no adapter selector.

Reuse ADR-0029's capability snapshot plumbing.

Not built: codec selection, PIN/passkey UI or multiple adapters. Codec selection shares audio's
missing inbound-channel prerequisite with app volume/mute controls.

Items 2 and 3 are superseded. The agent now registers `DisplayYesNo` and holds each confirmation,
authorization and service request for the user through `pairing_request` and
`bluetooth:answer_pairing`, refusing devices that are not invited (adapter visible, or this shell
pairing them). Codec selection now lives in audio: `audio:set_bluetooth_profile` switches a BlueZ
device's PipeWire card profile. PIN and passkey entry are still refused.

## 0031. Tray controller: hand-written SNI/DBusMenu host, IconName preference, no cache-busting

1. **Proxy choice.** Reject `system-tray`: coupled Watcher/Host registration, verified pixmap
   height-index bug, and raw bytes needing validation and encoding. Hand-write the small interface
   and recursive menu bindings.
2. **Watcher/Host registration.** Request the watcher name without replacement or DoNotQueue. Treat
   NameTaken as success and register our Host against the existing owner for standalone use or
   desktop coexistence.
3. **Registry identity.** Resolve the caller's service to a D-Bus unique name before using it as key
   or spool filename. Raw service strings permit filename injection/path traversal. Historical
   spool:
   `/dev/shm/obelisk-$UID/tray/{sanitized_unique_name}.png`.
4. **Icon preference.** Pass IconName to the Renderer; decode only as fallback. Choose the largest
   pixmap up to 128 px, with no minimum; Lua owns display size.
5. **Menus.** Fetch full layout at registration and LayoutUpdated. Refresh lazy submenus through
   AboutToShow before rendering, avoiding empty menus.
6. **Click semantics.** Gate item-is-menu centrally: Activate no-ops for menu-only items; menu
   selection sends DBusMenu's clicked event.
7. **Deferred actions.** Do not build SecondaryActivate, ContextMenu or Scroll because no known
   consumer needs them; modern items supply a Menu.
8. **PNG encoding.** Choose encode-only `png` over `image`'s unused decoding machinery.

Reuse ADR-0029's capability snapshot plumbing.

Amendment, ADR-0054: the spool overwrites in place, but Renderer texture keys use path, modification
time and length, fixing stale icons without changing the no-spool-suffix decision.

Amendment to decision 5: `RegisterStatusNotifierItem` replies once the sender passes the check, and a
spawned task fetches the item, as KDE's and Quickshell's watchers do. `TrayController::new` no longer
awaits host registration or adoption, which froze the Supervisor when a tray app raced it at boot.

## 0032. Idle capability splits transport but keeps one controller

One Supervisor controller owns Wayland idle notification and logind inhibition. One idle-notify
listener per duration fans out registrations; reload cleanup uses generation reset. Use
get_idle_notification; no presence-sensor exclusion. Deliver idled/resumed through IdleEvent,
because these are edges, not revisioned state.

Use logind `Inhibit(what="idle", who="obelisk", why=reason, mode="block")` on the system bus. The
fd releases the hold after a crash. It covers automatic idle actions, not explicit sleep, shutdown
or lid-switch. Refcount generation holds; reset clears the count.

Rejected: Wayland idle-inhibit. It splits ownership and requires a surface the Supervisor does not
own.

Enable wayland-protocols' staging feature for idle-notify. Missing protocol or a failed dedicated
Wayland connection yields a logged inert notifier. Inhibition still uses the system bus; requests
may fail.

## 0033. Notifications advertises a real capability set, with Lua-configured sound and DND

Advertise action-icons, actions, body, body-hyperlinks, body-images, body-markup, icon-static,
persistence, sound and inline-reply. Exclude icon-multi because Notify has no multi-size shape;
inline reply follows KDE `x-kde-reply`.

Keep allowlisted bold, italic, underline, link and image spans. Image paths and action icons require
absolute regular files under allowed system/user icon directories and within the image-data cap.
Bare theme names and arbitrary markup fail. Renderer span support and full theme lookup are outside.

Keep two-argument ActionInvoked. Encode reply text as `inline-reply::<text>`; a bare key is
malformed. A third argument was rejected because it breaks client introspection.

Amended: that encoding reached no consumer. KDE `x-kde-reply` defines
`NotificationReplied(uint32 id, string text)` in Plasma 5.18; clients listen for that signal.
`reply` honours `resident` and emits `NotificationClosed(id, reason=2)` when it removes, as
`invoke_action` does. `ActionInvoked` keeps two arguments and its introspection.

Sound priority is suppress-sound, trusted sound-file, configured urgency sound, then silence. Ignore
sound-name without theme resolution. Playback uses an internal PipeWire channel. DND is Supervisor-
global, gates only sound and resets on restart. Critical notifications bypass DND and automatic
expiry; Lua owns popup policy.

Amended: sound-name resolves to the freedesktop theme's `sounds/freedesktop/stereo/<name>.oga`, only
in place of a configured urgency sound, so a config that registers none plays only a client's
sound-file. set_sound, sound-file and sound-name share sound roots (`/usr/share`, `/usr/local/share`,
`/opt`, `$XDG_DATA_HOME`), kept apart from the icon roots. Playback decodes Ogg Vorbis, what the
theme ships, and 16-bit PCM WAV, what Telegram's sound-file is, picked by header and capped at 4
MiB, 30 seconds, two channels and 8-192 kHz; one sound waits behind the one playing and later ones
drop, and playback gives up after the sound's length plus two seconds.
`set_quiet` gates non-critical sounds like DND without changing it, so a config can stay silent while
locked or blanked. `set_app_muted` silences all sound from an app that plays its own, matched exactly
on desktop-entry or app name. The app's stream starts after ours, so nothing can detect it.

Use snapshots because each mutation changes feed or DND state. A 20-entry feed views a 100-entry
FIFO so actions resolve outside the feed. Replacement without a fresh image deletes the old spool;
eviction deletes the evicted image. Historical spool:
`/dev/shm/obelisk-$UID/notifications/notif-{id}.png`.

Add reply, per-urgency sound and DND writes alongside dismiss; expose urgency, reply availability,
and structured body spans.

Amendment: the name is queued for, not requested with `DoNotQueue`. A daemon that had it first and then
exited left the session without notifications until the shell restarted.

## 0034. Keyboard backlight, locks, layout, camera privacy, and Arch update checking

Add domain-named hardware capabilities rather than a generic adapter abstraction before any caller
needs polymorphic dispatch.

### 0034.1. Keyboard backlight reads the sysfs LED and writes through logind

Amended: UPower 1.91.4 emitted no `BrightnessChanged` for the firmware hotkey on the development
machine, so the OSD never moved. The kernel does notify, so UPower is dropped.

1. Use the first `*::kbd_backlight` LED under `/sys/class/leds` with `max_brightness > 0`.
2. `brightness_hw_changed` raises `POLLPRI` for hardware changes such as the hotkey. Open it before
   the initial read and re-read `brightness` on each one.
3. Write through logind `SetBrightness("leds", …)` on the reused system bus, as screen brightness
   does. The kernel does not notify software writes, so a write reads `brightness` back.
4. Convert raw steps to rounded, clamped percentages and back.
5. Missing hardware yields -1 and no-op writes, with one diagnostic.

Known limitation: another process's software write (e.g. `brightnessctl`) shows at the next hardware
change or Obelisk write. A driver without `brightness_hw_changed` shows only Obelisk's writes.

Rejected: polling `brightness`, as Quickshell does every 100ms. It sees everything, at ten wakeups a
second forever, for a change the kernel already announces.

### 0034.2. Keyboard lock state uses evdev, keyboard layout gets its own narrow compositor trait

1. Evdev supplies initial/live lock LEDs; sysfs is a static fallback. Physical Caps Lock changed
   sysfs but emitted no inotify events. Missing access defaults false with a diagnostic.

   Amendment: the `evdev` crate is gone. The same LEDs are `EVIOCGBIT`, `EVIOCGLED`, and `AsyncFd`
   on the first readable `/dev/input/event*` with `LED_CAPSL`, via nix's ioctl macros; `SYN_DROPPED`
   triggers an `EVIOCGLED` resync. Sysfs stays the one-shot fallback.

   Amendment: without evdev access, sysfs was read once and froze. It is now polled every 250 ms,
   3 reads per tick, only while no `/dev/input` node opens; a udev `input` event re-resolves the LEDs
   and retries evdev. 0034.1 rejected polling the backlight because the kernel announces its
   changes; lock LEDs announce nothing (no inotify, no uevent). Rejected: our own `uaccess` rule
   for keyboards, which would let the session read every keystroke.

   Amendment, ADR-0446: no one keyboard is followed any more, and sysfs is the source either way.
2. Keep a narrow keyboard-layout trait for Hyprland/niri, not a workspace abstraction.
3. Select one primary keyboard and expose index-based switching; Lua computes cycling. ADR-0205
   keeps the one-keyboard selection and corrects what "primary" means on Hyprland.
4. Correction: niri reports layout index directly; Hyprland lacks reliable name-to-code correlation.
   Hyprland read-back remains last-known, a cycling gap. Superseded by ADR-0205: 0.56.2 reports the
   index itself, and its `main` keyboard is the one being typed on.

### 0034.3. Camera privacy: kernel-level detection primary, PipeWire supplementary

1. Detect raw V4L2 opens through device events plus fd inspection. The proposed streaming sysfs flag
   was absent on the webcam despite a recent kernel.
2. Use PipeWire only for application-name enrichment; raw camera clients never appear there. Fall
   back to process names. Superseded by item 3 for PipeWire camera users.
3. Amendment: a camera used through PipeWire (Firefox, Snapshot, OBS) is held open by the daemon,
   so the scan named `pipewire`, and the hardware `Video/Source` carried no client pid. PipeWire
   camera users now come from running `Stream/Input/Video` nodes linked to a camera source,
   named like microphones. A camera source is a `Video/Source` with `device.id` or
   `media.role = "Camera"`; portal screencasts have neither. The scan drops only the daemon's own
   pid (core info), never the client that registered a source, which any client could fake to hide
   its raw V4L2 use. Before PipeWire hydrates, and briefly after a reconnect, the daemon can show
   as "pipewire". Pid enrichment is removed.

### 0034.4. Arch update checking uses the `alpm` crate, not `checkupdates`/`expac` subprocesses

A user-owned database prototype synced as uid 1000 without fakeroot, downloading 8.9 MB and finding
the same three updates as checkupdates; this was a behavior test, not an independent C-source audit.

1. Keep updates separate from sysinfo scheduling; interval zero suspends it.
2. Publish packages, versions, sizes, last success and errors, not only a count.
3. The capability owns privileged installation and progress, reusing process helpers and Polkit.

Reject combining these unrelated hardware mechanisms into a flat capability bucket.

## 0035. Sysinfo capability: five IDL fields, two hwmon preference lists, watch-driven suspend

Expose five IDL fields through three independently scheduled tasks, with their own intervals.
RAM/swap share one read/interval; CPU/GPU temperatures share one scan/interval.

CPU uses busy/total procfs deltas, counting idle and iowait as idle; discard the prior sample on
resume so the first result is not an average across the dormant period. RAM uses MemAvailable; swap
uses SwapFree.

Resolve hwmon chips once because onboard sensors do not hotplug. CPU preference is k10temp, then
coretemp, with acpitz fallback; GPU preference is amdgpu, nouveau, then nvidia. Sort core
temperatures by `Core N` or `Tccd N` index; exclude package aggregates, Wi-Fi, NVMe and battery
sensors. A CPU chip with no per-core sensor reports its first one, such as `Tctl`. No matching GPU
returns -1, not zero.

Intervals start at zero. Zero awaits configuration changes with no timer or wakeups. Three producers
update fields under one mutex and signal one push channel; each push bumps the capability revision.
No snapshot precedes a real sample.

Configure takes whole-second interval fields. Missing keys preserve values; any wrong-typed present
key rejects the whole call. Scheduling belongs to the Supervisor, not a generation.

Parameterize procfs and hwmon roots for temporary-directory tests. Split CPU, RAM, temperature and
controller modules by concern; no speculative cross-controller trait.

## 0036. Mpris capability: playerctld excluded, track-identity caching, strict seek state

1. **Discovery filter.** Exclude the exact playerctld bus suffix because its Identity duplicates the
   proxied player; exclude CanControl=false at registration. Other clients may use playerctld.
2. **Selection policy.** Publish all players; Lua chooses the display. No native active player.
3. **Album art.** Accept canonicalized existing file URLs without a directory allowlist; player
   caches vary. No spool copy, HTTP fetching or network image loader.
4. **Identity and unavailable length.** Use the bus suffix as ID and reconstruct it on writes. Missing
   or wrong-typed length is -1.
5. **Seeking.** Use SetPosition with a known track ID, otherwise relative Seek. Clamp the target to
   cached bounds in the Supervisor. Live mpv-mpris testing accepted a wrong track ID, so the
   upstream staleness guard was insufficient. Update position only from real signals.
6. **Metadata caching.** Track identity combines track ID, URL and title. A change starts a new
   track; unchanged identity preserves art/length when updates omit or malform them.
7. **Failure and discovery.** A transient read failure degrades the field, not the player. Discover
   through startup ListNames and NameOwnerChanged.
8. **Ownership.** One capability with per-player producers sharing a state mutex, following
   ADR-0035. Split watcher, player and controller on the session bus.

## 0037. Capability roster: generic push, per-module dispatch, no merged channel

The 2026-08-27 review found contained capability logic but duplicated snapshot/dispatch edges, with
four Renderer seeds for nine snapshot capabilities.

1. **Generic push.** Replace per-capability snapshot helpers with one Serialize-based helper; the
   capability name selects the payload, following ADR-0029.
2. **Shared roster.** Pre-seed one nil-valued Lua signal per roster entry. Assert roster membership
   on Supervisor pushes to catch omissions before config boot. Unrostered names retain lazy lookup.
3. **Module-owned dispatch.** Each capability parses arguments, selects actions and spawns work;
   main keeps a literal match. Controllers own network/Bluetooth state and pending network intent;
   scan-start/discovery-clear events use normal channels for FIFO ordering.

Rejected: merging single-variant capability channels. One select arm per capability was cheaper than
controller serialization plus permanent idle/audio exceptions. Revisit if a producer cannot reach
main's select.

Amendment, ADR-0076: the shared Capability enum replaces the string roster and membership assert;
one exhaustive capability-module match replaces main's string match. Channel rejection remains;
ADR-0070's lazy-start wrappers had grown each one-line select arm to six lines.

## 0038. Surfaces come from `shell.lua`, not a fixed role enum

Delivery depends on sharing the scene and Wayland thread in ADR-0039.

1. **Declarations are the source.** Remove the fixed SurfaceRole enum and creation calls. Bar,
   overlay and wallpaper names become config IDs.
2. **Fixed declared set per generation.** Objects are created at startup. Adding/removing
   declarations or changing layer/anchor/monitor/namespace requires a swap. Visibility,
   protocol-mutable margins,
   exclusive zones, keyboard interactivity and size update in place. Object lifetime was amended.
3. **Per-output instances.** Expand declarations to `{id}@{output}`. Monitor hotplug adjusts
   instances without a generation swap because the declaration is unchanged.
4. **Role properties.** Add namespace for compositor rules, keyboard interactivity for typing, and
   margin for edge offsets. Padding cannot replace margin.
5. **Input regions.** Keep the bounding-box union per surface when content is smaller.

Rejected: one fixed popup overlay. It cannot provide independent namespaces, keyboard focus,
layering, per-output content or exclusive zones; zero-overhead did not justify it.

Amendments: ADR-0078 adds exclusive Ignore without changing the in-place property list. ADR-0049
makes popup/window visibility create/destroy protocol objects because popup creation needs an input
serial and consumes its positioner. ADR-0088 applies it to panels because layer-shell remapping
failed. The declared set remains fixed. ADR-0246 lets a panel leave its output to the compositor.

Scope reversals: ADR-0040 adds deferred window/popup roles and corrects the claim that click-outside
dismissal has no portable answer, using popup grabs. ADR-0042 reverses the
Supervisor-owned lock-client plan: the compositor stays locked after client death and hides
non-lock surfaces, so an ordinary Renderer surface cannot paint the lock UI.
## 0039. The Lua VM, retained scene, and paint pass share the Wayland dispatch thread

Move Lua, Loader, retained Scene and painting to the Wayland dispatch thread. Lua and its values
make the scene non-Send; it must share the GL context's thread. The socket thread becomes framed I/O
forwarding only.

1. Construct Loader, signals, rescue state and Scene on the Wayland thread, not by cross-thread
handoff.

2. Replace readiness/presentation/activation channels with direct calls; secure submission sends an
outbound frame.

3. Share one ShapingHandle between sizing and painting, avoiding two roughly one-second FontSystem
startups; shaping stays off-thread.

4. Delete placeholder output sizes and use real per-surface sizes. Deferred as amended below.

5. Give overlay input-region calculation its production caller, following ADR-0038 decision 5.

Amendment: decision 4 needed ADR-0038's unified surface IDs, not just shared-thread access, so it
moved to Phase 20. Decisions 1–3 shipped with this refactor; 5 was unaffected. The claim that the 5
ms Lua CPU cap was already enforced was also wrong: pcall could catch hook errors and coroutines
escaped per-thread hooks. Those gaps were found in review and were being closed.

Trade-off: slow config evaluation now blocks Wayland dispatch. Off-thread shaping and evaluating
only on config edits limit that cost; snapshot pushes do not rerun the config. The CPU-cap
qualification above remains part of that assessment.

Rejected: ship resolved trees between threads. It adds bidirectional crossings to input and surface
creation, must resolve/drop Lua values and reopens cache invalidation. Evaluation errors already
reach rescue in-process. Moving EGL to the socket thread merely moves the same lifetime problem
because configure events and EGL surface lifetime depend on Wayland dispatch.

Scope: thread ownership only. Painting, declared-surface management and input remain separate work;
the refactor initially retains the same fixed surfaces and handshake.

## 0040. Four surface roles: panel, window, popup, lock

Replace ADR-0038's window/popup non-goals with four Lua constructors matching Wayland roles.

1. **Separate constructors.** Panel, window, popup and lock map to layer-shell, xdg_toplevel,
xdg_popup and session-lock surfaces. Reject a shared kind-discriminated schema because most properties
are disjoint. Rename surface to panel without an alias; surface remains the umbrella term.

2. **Native popups.** Parent to a panel or window before first commit, using the null-parent
creation path. A real popup grab provides focus and click-outside dismissal, correcting ADR-0038.
Denied grabs are normal; grabs require a real input serial before mapping. Destroy nested popups in
reverse order.

3. **Click-derived positioning.** Pass the clicked node's parent-surface-relative rect to Lua. Popup
size and anchor rect must be nonzero. Defaults are flip-y and slide-x; protocol precedence is flip,
slide, then resize. No new node identity mechanism is needed.

4. **Reuse staging.** Windows follow null-buffer commit, configure, ack and attach like panels.
Window state arrays and xdg_surface acknowledgments differ; min/max hints are advisory and fullscreen
configure is binding. Expose title, app ID, size hints and a declinable close callback. Request server
decoration but build no client frame.

5. **Use SCTK with one escape hatch.** SCTK 0.21.1 wraps the required shell/window/popup/positioner
operations. Reach through to xdg_popup.grab where it lacks a wrapper; the engine owns bookkeeping.

Lock-client process ownership is deferred to the ADR-0010 reconsideration. Content requires the
paint pass and declared-surface manager; popups also need input routing. Adding/removing any role
still requires a topology swap, with instancing following ADR-0038.

## 0041. `obelisk.screens` is Renderer-sourced; variants are a Lua loop

1. Lua loops already provide per-screen iteration; no variants/repeater constructor.

2. Screens are a Renderer-local signal from existing output bindings, not a second Supervisor
geometry source.

3. Identity is the declared ID set. Monitor All changes instances in place; explicit loops can change
IDs and require a swap.

4. Hotplug reuses evaluation, topology comparison and rollback from the file-edit reload path.

Screens own geometry; workspaces reference connector names without duplicating it.

## 0042. The Renderer holds `ext_session_lock_v1`; the Supervisor supervises the lock client

Supersedes ADR-0010's lock-client ownership, not its idle-notify ownership.

The Renderer must hold the lock to paint its connection-scoped lock surfaces. The compositor stays
locked after client death. The Supervisor retains lock decisions, authentication and client
supervision; secrets use secure submission to the PAM worker.

No overlapping generation swap while locked; topology edits queue until unlock, but in-place reloads
continue. Maintain one lock surface per output. Handle denied and subsequently finished locks
distinctly; only successful authentication permits unlock, with a display sync before exit.

Recovery after client death depends on compositor lock-restore policy; respawning is not a portable
guarantee of recovery.

## 0043. Memory budget: declared fonts, atlas eviction, and PSS as the measurement

Target: 50 MB PSS per monitor for shell processes at steady state, not a measured achievement.

1. Report three measurements separately:
   1. Steady-state summed PSS across Supervisor and Renderers against the budget.
   2. Per-Renderer USS with private clean and dirty pages.
   3. Handoff peak while both generations live, not folded into steady state.
   GPU memory comes from DRM fdinfo, not smaps; deduplicate by device/client ID.

2. Load only config-declared font families and fallbacks at startup. No per-node family or live chain
reload; missing coverage can render tofu. Lazy system discovery is an upgrade.

3. Clear the whole glyph atlas above a page threshold while idle, then rebuild on demand. Pages are
512×512 RGBA8, 1 MiB each; no per-glyph eviction API exists.

4. Size buffers to surfaces. A 2560×1440 RGBA8 buffer costs about 14 MiB before double/triple
buffering.

No allocator replacement before measurement.

First measurement, niri/i915, one 1920×1200 output, Mesa 26.2.1: 149.7 MiB steady PSS, 196.9 MiB
handoff, exceeding the target. Renderer PSS was 137.0 MiB with declared fonts versus 2207.9 MiB with
2648 system faces. LLVM accounted for 82.3 MiB; mapped fonts only 0.1 MiB. The system-font fallback
remained a hazard. Atlas growth was not tested by this short run. Whether to exclude driver
libraries from the target remained undecided.

Correction (2026-11-12, decision 3): the renderer never clears or evicts the glyph atlas. `App` keeps
one `TextPainter` and `femtovg::Canvas` for the process lifetime; `femtovg` 0.27.0 keeps
`GlyphAtlas::clear` crate-private with no public atlas-clear API and gates page counts behind
`debug_inspector`, which `renderer` disables. Dropping the canvas frees the atlas but drops kept
layers, scratch targets, and image textures. The upgrade path is an upstream `femtovg` atlas-clear API.

Data below is from the 2026-11-12 historical audit in issue #72, not revalidated here, on a headless
release build pinned to one core with no compositor and no GPU. No real-hardware A/B was done, and
variable-font weight tweens were not measured. Each `512×512` RGBA8 page is 1 MiB and the atlas
appends pages without an internal cap, so 12 pages in the 600-frame `font_size` tween is an
observation, not a hard global memory ceiling. Rasters key by 0.1 px steps at about 2.5 ms/frame in
a `font_size` tween; dropping the canvas cost 2.5 ms plus a 33.5 to 35.1 ms first paint versus
0.109 ms warm.

| Workload | Atlas pages, 1 MiB each |
| --- | --- |
| Bar and panel, 65 labels at 3 sizes | 1 |
| 10,000 distinct 40-char titles | 1 |
| 2,000 wrapped 200-char bodies | 1 |
| A day's mix, 4 sizes × 2 weights | 5 |
| Uniform `scale` tween, 600 frames | 1 |
| `font_size` tween 14 to 28, 120 frames | 3 |
| `font_size` tween 14 to 28, 600 frames | 12 |

## 0044. Signals resolve at layout time, and a push marks the scene dirty

1. Resolve property signals at layout time; passing a handle is reactive, calling get during
evaluation is a snapshot. Nil uses the property default; topology fields reject signals.

2. A push marks one scene-wide dirty bit and reapplies the retained tree without rerunning Lua.
Per-surface invalidation is an upgrade only if profiling justifies a dependency graph.

3. No memoization or dependency graph. Value-cloned computed dependencies can grow exponentially;
shared identity would be needed for caching, and the evaluation CPU cap bounds the work.

4. Keep one Lua VM per generation and drop retained values before it. The corrected reason is weak
Lua references and invalid-state access, not a refcount leak. In-place reload does not reset it.

5. Named writable state survives in-place reload, not a generation swap. Changed scalar seeds reseed
it; unchanged seeds preserve runtime writes. Fresh table identities do not count as edits.

Rejected: rerun config on each push, which adds evaluation cost and changes callback identities.
List expansion remained deferred in this pass.

Amendment (2026-09-16): decision 2's profiling was done, and it does not justify the upgrade. A
prototype recorded each instance's read set during its resolve and pushed only the instances whose
set named the written cell. It narrowed almost perfectly -- 409 of 451 passes visited 1 of 22
surfaces -- and bought 21%: on `dev-config` driven by a 30fps `state` push, 3.30ms to 2.62ms per
resolve at 48 bound nodes, 4.72ms to 3.89ms at 256, CPU 12.6% to 9.9%. The win is small because
`bar@eDP-1` is 377 of 458 nodes, and it is the surface that reads the signal. The remaining cost is
inside one surface, where per-surface invalidation cannot reach; only per-node could.

Two constraints for anyone who tries again, both found by breaking something:

1. **Structural signal properties have no reader to attribute to.** `hover`, `scroll` and `geometry`
   are copied through raw by `node::resolve_properties` and read later off the retained map, never
   through `Signal::get_value`, so a hover write names a cell no surface recorded reading and its
   surface is never invalidated. This broke `socket::tests::a_popup_bound_to_a_hover_slot_opens_for_that_slot_alone_and_closes_when_the_pointer_leaves`:
   every tooltip and scroll view in the shell. A scheme that tracks reads must record these
   explicitly at the point they are copied.

2. **The objection is untracked writes, not dynamic dependencies.** ADR-0178 rejected per-surface
   dirtiness because config getters "may read the clock or a mutable upvalue". Dynamic dependencies
   are fine: a getter re-records its read set on the pass that answers its input, so the observed set
   is correct one pass after any tracked input moves. What breaks is a getter reading mutable state
   that is not a signal. One surface's `map` writes a plain upvalue; another reads only that upvalue,
   records an empty read set, and is never invalidated. Measured: 297 distinct values displayed on the
   baseline over 10s, 2 on the prototype, then frozen. Silent staleness, which is worse than the CPU.
   Closing it needs a stated reactivity contract -- a getter reads only signals and pure data -- not a
   fallback for function children, because the same hole exists without one.

Kept from that work: `Scene::apply_admitting` snapshots only the instances it visits rather than
cloning every retained tree, which is 21 needless deep clones per push on `dev-config`.

Amended by ADR-0270: decision 3 is reversed; a node's resolve is kept across passes until a cell it
read is written.

## 0045. Nodes reconcile by scoped `id`, and `list` items by `key`

1. Optional node IDs are parent-scoped reconciliation hints, not global addresses. Duplicate sibling
IDs are errors.

2. Match explicit IDs only to the same ID; anonymous nodes match only anonymous nodes by position.
Unmatched IDs never inherit positional nodes. Retire unclaimed subtrees child-first.

3. List keys are optional functions of source elements returning strings. Duplicate keys are errors;
no key means index matching, with rebuild cost after insertion.

List implementation was still deferred. Top-level surface IDs remained required and unique.

ADR-0143 supersedes decision 2's child-first retirement requirement; identity matching stays.

## 0046. Rescue renders out of band when no scene survives

1. Reload failure retains the working scene and reports through obelisk.rescue. Startup failure has no
scene and needs an independent display path.

2. The Supervisor re-execs a rescue process with hardcoded Rust drawing, no Lua, capabilities,
generation ID or authority; reap it once a real generation presents.

3. Display the error and config location only, not a fallback shell or recovery UI.

Rejected: a default Lua config depends on the failing machinery; stderr alone is invisible to users
launching from a session.

## 0047. The config is a directory, not a file

1. Restrict require to the config directory's ?.lua and ?/init.lua paths, not system Lua modules;
native module loading remains disabled.

2. Clear required-module caches on re-evaluation because the generation's VM survives reload.

3. Recursively watch Lua files and filter unchanged content hashes. Watching only successfully loaded
modules would prevent recovery from a broken first evaluation.

Lua's module cache provides singletons; parent-scoped IDs make modules reusable.

## 0048. The config VM drops the blocking parts of the Lua stdlib

Use an explicit Lua library set. Omit io and os, then restore only time, date, clock and getenv.
Keep coroutine/string/table/math/utf8; debug, FFI and native module loading remain unavailable.

Blocking syscalls stall Wayland dispatch and evade instruction-based CPU limits. Process commands
must use the managed callback API; os.exit would terminate a generation outside its lifecycle.
Direct file I/O is a deliberate loss, covered for now by require or subprocess helpers.

Rejected: merely document the hazard, or restore a separate Lua thread just to accommodate it. A
native asynchronous file reader waits for a caller.

## 0049. Popups and windows are created when shown, not at generation startup

1. Separate declaration lifetime from protocol objects: panels originally lasted a generation, locks a lock
session, and popups/windows only while shown.

2. Visibility creates/destroys popup/window objects through dirty re-resolution.

3. Opening a declared popup is a value change, not topology; unopened declarations allocate no
Wayland/EGL objects.

No live popup repositioning; recreate per open. Destroy nested popups child-first. Amendments: keep
the input serial armed through the poll-loop apply, then disarm it. A requested grab without a
serial refuses creation. Build PopupSpec from resolved properties so anchor signals follow clicks,
while validating literal mistakes during evaluation.

## 0050. Pointer hit-testing walks a path, a click is press-and-release on one node, and focus attributes the secret

1. Hit-testing returns the ancestor path. Half-open bounds and ancestor clipping must agree with
painting. Accumulate parent-relative rects for surface-local coordinates.

2. Press arms; release must match surface, rect and button. Moving the target cancels the click.
Support left/right/middle, not an ambiguous catch-all button.

3. Call on_click(rect, button) with surface-local logical geometry and a button-name string. Config
routes the rect to its chosen popup. Callback errors are logged, not fatal.

4. Focus selects the secure submission target. No focused field means no secret frame; zeroize either
way. Leaving focus clears it. All supported pointer buttons qualify as real input.

No portable panel click-outside grab. Existing button-agnostic callbacks now also receive
right/middle clicks; left-only policy belongs to config.

## 0051. A popup anchors to one parent instance, and a compositor dismissal latches

1. Anchor to the parent instance receiving the arming click. A non-grabbing open without a click uses
the first parent instance; never expand one popup across every monitor.

2. Compositor dismissal drops the handle, calls on_dismiss and latches recreation until new pointer
input. A false/true visibility cycle within one batch cannot be the latch.

3. A requested grab without a serial means no popup, not a silently ungrabbed popup. Compositor denial
follows normal dismissal handling.

Drop nested handles child-first; latches die with the generation. Known limit at delivery:
release-triggered grabs work on niri but fail wlroots serial validation on sway/Hyprland. An
on-press hook was not yet available.

## 0052. The session lock is commanded through a capability, and its surfaces live for the lock

1. Expose lock through generic capability invocation, with no Lua unlock action. Only PAM success
authorizes unlock; a script-callable unlock would bypass authentication.

2. Declare one root lock node. Retain it from startup, but create per-output protocol surfaces only
for the lock. Visibility, monitor selection and geometry are protocol-owned.

3. Refuse acquisition without a working lock tree and exactly one lock/authenticate secure field.
Veto in-place edits removing that field while locked; otherwise the user can be stranded.

4. Acquisition failures use rescue; authentication failures use lock state with an attempts counter
so repeated identical errors remain observable.

Secure fields read the keyboard directly. The Supervisor returns an authenticated unlock command;
the Renderer does not interpret PAM outcomes itself. Compositor-initiated teardown uses the
protocol's legal unlock-and-destroy verb without initiating an unlock. Idle callback delivery and a
built-in fallback lock screen were not built in this pass.

## 0053. Five specified capabilities were never given a phase, and a bar is what found them

A real bar exposed capabilities specified without implementation phases.

1. Build battery, system clock and missing audio fields first; schedule brightness, workspaces and
power separately rather than deciding compositor architecture incidentally.

2. Push time only when the epoch second changes. Minute-only UI still causes excess work; configurable
cadence remains an upgrade.

3. Align the audio payload with the spec while retaining PID attribution. Master volume/mute are real;
per-app fields are placeholders pending subscriptions. Distinguish mixer Props from unrelated ALSA
Props by channelVolumes.

Later brightness work uses udev plus a 30-second fallback, deterministic firmware/platform/raw
device preference, and unprivileged logind writes. No hardware means no snapshot, not zero. Later
power work makes fields independently optional across UPower and power-profiles-daemon; UPower was
live-verified, profile-daemon support was not. Writable system.state and its producer remained
undecided.

## 0054. The icon theme resolver lives in the renderer, and `image` is the node that draws a file

1. Resolve icon themes in the Renderer; a synchronous Supervisor lookup would block the dispatch
thread and require a missing request/response protocol.

Amendment: the `freedesktop-icons` crate is gone. The renderer parses `index.theme` itself. Distance
is `Size * Scale` against the requested device pixels. `Inherits` keeps `hicolor` where it was
listed; it is also the implicit last fallback. Every data-dir copy of a theme contributes parents,
so an empty home `Inherits` does not hide the system copy's parents. A copy of a theme with no
`index.theme` of its own uses the index from the first base that has one. Bases are `~/.icons`, then
each data dir's `icons`; after `hicolor`, a bare `<base>/<name>.<ext>` is tried, then each data
dir's `pixmaps` and `/usr/share/pixmaps`.

2. Absolute icon names draw files directly; other names use theme resolution.

Amendment (#183, #209): `icon.name` also takes a list, and the first entry that resolves draws; a
listed path counts only while its file exists. The config's `icon_theme` and its parents come before
the desktop's theme, name by name. A `hicolor` the shell's theme inherits waits until after the
desktop's theme, since most themes list it. Each applied config load forgets resolved icons.

3. Add image for non-square path-based content; icon adds square sizing and name resolution.

4. Rasterize SVG with resvg and decode raster formats with femtovg's image dependency. Cache by
resolved path and pixel size.

5. Defer app-ID/desktop-entry lookup; no separate Lua find_icon API.

6. Include file mtime and length in cache keys so overwritten tray spools refresh.

7. Queue texture deletion until before the next frame; recorded draws still reference IDs until
flush.

Byte-bounded LRU and off-thread misses were not built; the initial cache was count-bounded FIFO.

## 0055. Wallpaper is an `image` on a Background panel, not a capability

1. Remove the wallpaper capability. Config owns the Background panel, monitor and image source.

2. Change wallpaper through named state, not IPC. Durable runtime selection was not implemented.

3. Image fit modes are cover, contain and stretch. Cover is default; no tile without a caller.

4. Keep ADR-0002's transitions deferred. Immediate texture replacement implements its first-frame/
reload branch, not an animation system.

5. Expose config_dir from the actually loaded shell.lua location for bundled assets.

No picker or folder scan in this pass. A 3840×2160 RGBA texture costs roughly 32 MB; measurement was
left to the memory harness.

## 0056. `workspaces` speaks niri, and its documented contract is wrong in three places

1. Implement niri first without a compositor trait. Missing niri leaves state nil; a second tested
implementation must justify abstraction.

2. Use a separate event socket from keyboard to preserve controller lifetimes. A third consumer could
justify a shared owner; two did not.

3. Publish ordered workspace entries with stable ID, display index and optional name. Focus takes
the stable ID, not the index.

4. Focused-workspace is optional per output because global focus belongs to only one output.

5. Omit unavailable niri fullscreen state rather than fabricate false; class maps to app_id.

No window list beyond the focused client, or special-workspace model. Amendment, ADR-0075: move
compositor probing to a shared top-level module; keep niri types local.

Amendment, ADR-0247: decision 2's niri/Hyprland reader now feeds `windows` too, the third consumer
that justified sharing it instead of a second connection.

Amendment: `keyboard`'s layout now comes from that reader too, so niri and Hyprland events are
decoded once. Starting `keyboard` starts the reader.

## 0057. `json.decode` is one function on the engine's existing null mapping

1. Reuse the capability payload converter. JSON null becomes Lua nil, not a sentinel; null array
elements leave holes that stop ipairs.

2. Decode failures return nil plus a message, including non-UTF-8 input and Lua conversion errors.

3. Success returns one value, failure two; a trailing nil on success changes Lua call arity.

4. No encoder until a caller needs it.

Rejected: jq pipelines, query libraries or a second Lua parser. Lua already queries tables, and a
second converter would disagree on null. Decoding null succeeds with nil and no error message.

## 0058. A crashed Renderer is detected and respawned, because a lock cannot be recovered otherwise

1. Watch the authoritative child's exit directly, not failed capability pushes.

2. Classify clean/nonzero/signal exits and include lock state in the diagnostic.

3. Bound restarts to prevent strobing failure loops: implementation uses three within 60 seconds.

4. Reacquire an active lock on replacement, with a new acquisition identity, only if the on-disk
config still passes the single-authentication-field predicate. Log denied takeover.

Amendment to decision 3: after three deaths in 60 seconds the Supervisor waits 30 seconds with a
fresh window instead of exiting; giving up left a locked session blank when a game took the VRAM.

Nested niri takeover was measured working; other compositors may refuse it. Do not pin an older
config silently, restart the whole stack and lose lock knowledge, or ask a dead client to recover
itself. Replacement loses named state. Supervisor death remained unhandled in this pass.

Amended by ADR-0390: exit codes 69 and 71 stop the Supervisor before the brake; no respawn.

## 0059. The Renderer exits when the Supervisor is gone, and a service manager reruns the pair

1. Treat inbound disconnection separately from an empty queue and exit the Renderer with code 70.

2. Exit while locked without unlocking. Flush pending lock requests; avoid normal destructor teardown
that would send an illegal destroy for an acquired lock.

3. A tripped Renderer restart brake exits the Supervisor with code 3; the service unit prevents
restarting that code.

4. Let the service manager restart and collect the pair and its children, scoped to the graphical
session. Compositor startup commands alone do not supervise them.

Rejected: reconnect to fresh Supervisor state or let the Renderer spawn its own authority. A
persistent lock marker was not built yet.

Decision 4 is superseded, and 3 by the ADR-0058 amendment. Nothing restarts the pair; the service
unit is deleted.

Amendment, ADR-0445: a panic in the Supervisor restarts the pair in place.

## 0060. A restarted Supervisor learns the session was locked from a file in the runtime directory

1. Keep the lock fact in $XDG_RUNTIME_DIR/obelisk-session-locked so it survives SIGKILL but not the
login session. Do not serialize transient attempts or acquisition state.

2. Drive it from Renderer outcomes: Locked sets; Unlocked/Finished clear; Refused leaves it. Renderer
loss must not clear it, because the compositor remains locked.

3. Feed a startup marker into the existing reacquisition path, still gated by a valid on-disk
authentication field. Distinguish restart from crash replacement in diagnostics.

Nested niri verified recovery across Supervisor SIGKILL. File errors are logged; absence reads
unlocked. An externally unlocked session can leave a stale marker and cause one extra prompt; the
protocol cannot query lock state. Clean Supervisor shutdown must not clear the marker.

Amended by ADR-0222: the marker is `$XDG_RUNTIME_DIR/obelisk/session-locked`.

Amended by ADR-0391: the marker is `session-locked-<display>`, one per compositor.

Amendment, ADR-0445: the marker reads `asked` for a lock not sent yet, so a restart asks again but does not take the
session for locked. A clean stop removes it.

## 0061. Desktop entries are an enumerated capability, not a lookup call

Amends ADR-0054 decision 5.

1. Publish desktop entries as an applications snapshot, not a synchronous lookup.

2. Repeat entries in by_app_id rather than exposing zero-based indices to Lua. Exact matches precede
case-folded and reverse-DNS fallback matches.

3. Keep parsed argv Supervisor-side; launch by entry ID. Managed process.run has the wrong lifetime:
a generation swap would reap the GUI application.

4. Rescan at startup and explicit refresh, pushing only changes. No watcher generalization for
infrequent package-install events.

Deferred: localization, OnlyShowIn/NotShowIn, terminal guessing, embedded field-code stripping and
incremental scans. Terminal entries refuse without $TERMINAL; scans run off-thread.

## 0062. Hover is a signal the engine writes, not a callback it calls

1. Hover is readable state, not only callbacks whose leave edge can be lost during reconciliation.

2. The Renderer owns named, read-only hover and hover_rect signals. Keep the last rect on leave
because a closing popup still needs a valid anchor.

3. The hover property preserves its handle structurally rather than resolving it to a boolean.

4. Write only on boundary changes, not each motion event, to avoid unnecessary scene resolution.

5. Every node on the hit path is hovered, including composite ancestors.

No separate tooltip node, scrolling, animation, cursor changes or keyboard-focus equivalent in this
pass; a non-grabbing popup already supplies tooltip presentation.

Amended by ADR-0392: a hover name nothing holds or reads is dropped after a layout pass.

## 0063. A display list is what makes a repaint skippable

1. Build and execute one flat display list. Compare it with the last painted list before touching
GL; a parallel hash could drift from actual drawing.

2. Compare plain Rust values, not Lua table identity. Exact float equality is sufficient for repeated
parsed inputs; NaN costs an extra paint rather than a missed one.

3. Store precomputed ancestor-intersection clips per draw. Exclude fully clipped subtrees.

4. Invalidate on new/undefined buffers and remember a list only after a successful swap.

Measured 25-second A/B: Renderer CPU 0.80% to 0.60%, niri 0.52% to 0.36%; wallpaper repaints fell
from 2.23/s to zero. Resolution and cloning still visit every surface on each dirty push. Skipping
invisible resolution remained separate because config maps could have side effects.

**Amendment: swap damage.** A repaint still redraws the whole buffer but reports only what changed,
through `EGL_KHR`/`EXT_swap_buffers_with_damage`: one rect over the commands outside the old and new
lists' common prefix and suffix, plus one per command drawing a texture, since a landed decode,
capture or GIF frame changes pixels under an unchanged entry. A node's clip is already cut to its
own box, so a leaf's clip bounds it; a transformed group also counts its commands untransformed,
since the shader stage scissors by the raw clip. Full-surface damage made Hyprland re-blur a
3440x1440 layer every frame: 9-24 ms per 165 Hz frame callback, against 6-7.6 ms with damage. The
whole surface is still damaged with no prior list, on a resize, and past 32 rects.

## 0064. A masked field draws from a count the tree never holds

1. Pass secure character count beside the scene into painting, never as a retained property. Count
Unicode characters, not bytes.

2. Match the focused capability/action destination so another field cannot display its length.
Unfocused fields show placeholders; focus changes clear the buffer.

3. A keystroke requests paint without scene resolution; display-list equality narrows GPU work.

4. Probe the installed Obelisk PAM service per authentication, falling back to login when absent.
Naming a missing service would hit pam_deny on the observed system.

Leave the machine's PAM failure delay and lockout policy intact. No caret, placeholder styling or
general text editor in this pass.

## 0065. A font file is mapped once and shared, not copied per reader

1. Map font files once and share their Arc-backed bytes across shaping, cosmic-text and femtovg. Avoid
Canvas's copying font API. Measured private dirty fell 49.7 to 26.4 MB, RSS 192.5 to 166.3 MB;
deleting emoji entirely saved less than another 4 MB. Mapping accepts the existing risk of a font file
being modified in place.

2. Keep femtovg/OpenGL ES. The measured Mesa pages were shared clean; removing their mapping did not
justify replacing the renderer. CPU wallpaper buffers would cost 18.4 MB private dirty when
double-buffered at 1920×1200. Judge physical/private cost, not RSS alone.

No effort to shrink reserved virtual address space or compensate for the missing CJK font package.

## 0066. The icon path lookup is the paint loop, not the GPU

Profile before replacing rendering machinery. In 30 seconds, recording draws cost 165.1 ms versus
8.3 ms for flush; icon lookup alone took 1638 µs of each 1645 µs icon call.

Memoize (size, name) to path or absence for the process lifetime, matching the cached theme's
lifetime. Negative results matter because misses search the whole inheritance chain. Parsed
theme-index caching did not cache this lookup.

Measured afterward: icon resolution 79 µs, recording 39.1 ms, bar repaint 3.9 to 0.57 ms, GL phase
0.64% to 0.19% of a core. Keep swap pacing, per-image revision stat and scene cloning; none was the
measured bottleneck.

## 0067. The Wayland client addresses surfaces by position, the retained scene by identity

Keep Wayland protocol instances in a position-addressed vector and retained nodes identity-keyed.
Their callers hold different information; rekeying protocol events would add scans or allocations.
Indices also allow methods to borrow EGL, painting state and surfaces together.

Rejected: named map-state transitions without a real invariant. Candidate null-buffer staging does
not share map-state lifetime. Keep ID-taking entry points where callers actually hold IDs.

## 0068. Paint properties are parsed once at apply time, and a bad one fails the pass

Parse paint properties once during scene apply and reject malformed values through rollback,
including on hidden nodes. Per-frame default substitution disagreed with geometry validation and
could repeatedly log huge values.

Painting keeps only scale/focus-dependent arithmetic over typed data. Configure-time surface updates
retain their separate last-good-value rule. Geometry already parsed at apply time; there was no
second parser migration to build.

## 0069. A scroll offset is engine state the layout pass clamps

1. Store and apply scroll offset in scene geometry so painting, hit-testing and hover agree.
Measured cached applies: 200 rows 2.19 ms, 500 rows 6.14 ms; virtualization stays an upgrade.

2. The engine writes a named read-only scroll signal; Lua lacks the measured extents to clamp it.

3. Add a property to flowing containers, not a duplicate node kind.

4. Layout clamps to content minus viewport and writes back the value actually used.

5. A content-sized viewport has no scroll remainder and no-ops.

6. Prefer compositor pixel deltas; otherwise use value120 steps of three lines. Ignore deprecated
discrete data.

Amendment to decision 6: `value120` wins when the compositor sends it, as in ADR-0116, and pixels
count only without it (touchpads). niri and Hyprland send both, and their ~15px per notch scrolled
less than half the three lines.

Amendment, ADR-0077: apply the offset in the solved-geometry finish walk. Keep margins and spacing
in scroll bounds; taffy's CSS overflow bounds omit margins. No scrollbar until extent exposure is
needed.

Amended by ADR-0392: a scroll name nothing holds or reads is dropped after a layout pass.

## 0070. A capability starts when the config first reads it

1. First namespace access starts a capability, covering reads and invocations without a second
config-declared roster.

2. Startup is one-way for the Supervisor lifetime. Stopping would require bus-name, in-flight request
and snapshot/revision lifecycle rules.

3. Every generation resends idempotent starts; existing snapshots replay, new state begins nil.

4. Construct inline in the Supervisor loop. Startup enumeration can delay queued frames; asynchronous
construction is an upgrade if measured startup cost warrants it.

5. Secure-submit targets also start their backend; Polkit was then outside the snapshot roster.

6. Polkit registration/session-subject failures log and continue, including an already-owned agent.

7. Permit empty configs and zero surfaces; their presentation handshake completes without work.

Amendment to decision 4: every Supervisor D-Bus connection sets the 25s call timeout Qt, GDBus and
libdbus default to, so an inline start waits at most that per call and then takes its error path.

Amendment (2026-09-15): decision 4 no longer holds for `network`, `bluetooth` and `keyboard`, or for
polkit's registration. zbus fetches a proxy's properties with no call timeout, so a service that owns
its name but stops answering held the loop, and every lock frame behind it, for good; `network`'s
signal rebuilds did the same after start. Each now builds and handles its signals in its own task
and sends finished state, and its commands queue in that task's channel until the build lands, so
none is dropped and order holds. A failed build closes the task, so the next start retries.
Starts that wait only on the bus daemon or local files stay inline.

## 0071. The GL context is built by the first surface that needs it

1. Make EGL optional and initialize on the first surface bind. Hold the Wayland connection so its
lifetime guarantees the raw display pointer.

2. Candidates reach ready without loading GL; initialization moves after ActivateDraw. Measured
ready was 104 ms; first binding grew from about 2 to 30 ms.

3. Accept initialization failure occurring later rather than eagerly allocating a context solely to
prove it works. This creates a later-failure/rollback limitation.

Empty-config RSS fell 151 to 16 MB, PSS 37 to 13 MB. Verify with a real session and driver mappings;
unit tests cannot establish lazy GL loading.

Rejected since: starting EGL on a helper thread while the config evaluates. On NVIDIA the first frame came
7-8 ms later (87 to 94 ms), and evaluation plus the first resolve, the most it could save, take 15 ms.

## 0072. A tray item is addressed by the name it registered

1. Keep registered destination separate from resolved owner identity. Chromium tray properties accepted
the well-known destination but rejected reads addressed to its unique owner. The owner keys cleanup
and spool files; owner changes between lookup/read remain a risk.

2. Icon foreground supplies SVG currentColor and participates in the texture cache key. Rewrite
before usvg resolves it; leave files without currentColor unchanged.

No full CSS parser: textual color replacement can also match comments/attributes. Keep theme vectors
preferred over undersized pixmap fallback.

## 0073. The tray host asks the bus what is already there

At startup, enumerate both KDE and freedesktop StatusNotifierItem well-known names and adopt them
through the existing registration path. Keep live registration signals; duplicate adoption
overwrites the same identity.

This recovers apps that do not re-register after shell restart. Object-path-only registrations
remain undiscoverable without probing every bus connection; reject that expensive scan. Existing
liveness checks cover disconnects during adoption.

## 0074. The tray backend exposes what the spec defines

Framework coverage is judged against real application/protocol support, not only dev-config use.

1. Remove spools with items and sweep on startup. Concurrent Supervisors may temporarily erase each
other's icons; that debugging-only risk was accepted.

2. Publish Passive status; hiding is Lua policy, unlike side-effecting activation semantics.

3. Carry base, attention and overlay icon variants separately; Lua chooses presentation.

4. Add SecondaryActivate and Scroll. ItemIsMenu gates only primary activation; scrolling needs its own
parser rather than Activate's numeric coordinates.

5. Resolve item-local IconThemePath before theme names; reject path separators in icon names.

Deferred: unused legacy attention movies, X11 WindowId and category sorting.

Amended by ADR-0222: no startup sweep; each Supervisor spools into its own instance directory.

## 0075. Compositor detection is session-level, and `workspaces`' seam is a file

1. Move session compositor detection out of keyboard; keep the keyboard-shaped CompositorLink trait
with keyboard.

2. Use an explicit probe-precedence table and name unsupported sessions. XDG_CURRENT_DESKTOP is
diagnostic context, not evidence that a compositor is running.

3. Reduce neutral workspace/window rows, not niri types. Keep protocol mapping local and share
publication/deduplication behavior.

4. The extensibility boundary is a module, not a speculative trait. A second backend adds a sibling
and exhaustive match arms, retaining neutral reducer tests and wire fixtures.

Whether a future abstraction needs one trait or two remains undecided.

## 0076. The capability roster is a type, and the module tree mirrors it

1. Replace the string roster with shared Capability and exhaustive matches. Typed snapshot names replace
runtime membership assertions. Idle/Polkit were then explicit non-roster cases.

2. Capabilities owns controllers; main owns the loop. Race only receives, then process the winning
signal, so cancellation cannot discard an event during an awaited state rebuild. Keep separate typed
channels, not ADR-0037's rejected merged payload channel.

3. Organize by capability rather than D-Bus/hardware transport. Lock remains boot-created for restart
recovery and is passed into dispatch.

Follow-up, 2026-09-01: derive channel senders, receivers, selection and construction from one macro
list, exhaustively checked against the roster. Lock is the stated channel exception. Keep the signal
payload enum hand-written and exhaustively dispatched. Do not reorganize unrelated cohesive Renderer
files.

Amendment, ADR-0207: a Renderer file may split by concern where its tests move with the code;
the `layout/scene.rs` pass stays whole.

Amendment, 2026-12-24: one exception to point 3, `capabilities/logind.rs`. Five capabilities call
logind, and its proxies sat inside `idle` and `lock`, so the others imported from a sibling.
## 0077. The layout math is taffy's, not this crate's

Supersedes ADR-0023's hand-written arrangement, one-pass and descendant-positioning choices, but not
its unrelated deferred features.

1. Taffy sizes/positions; scene keeps identity, leases, parsing, scroll bounds and elision. Prepare,
   solve, finish; cache measurement; snap in paint.
2. Fix stretched descendants after content-size resolution; Fill/percent in indefinite flow is zero.
3. Hidden nodes leave layout; getters run once in declaration order. Keep Stretch overriding explicit
   size as existing behavior, not an unrelated config change.
4. Keep depth 64; worst-case stack fell about 1400 to 1040 KiB, including computed signals.

Fresh solver tree per apply. Persistent caching needs another reconciliation lifetime and waits for
measurement. ADR-0143 removes lease ownership in decision 1; transaction rollback stays.

Amended by ADR-0294: the solver tree now outlives the pass.

## 0078. `exclusive` is three answers, not a boolean

1. Add Ignore: reserve, respect reservations, or ignore without reserving, so backgrounds do not shrink
   below bars.
2. Use Respect for unresolved signal placeholders; temporary reserve/ignore moves other UI.
3. Reject unknown strings instead of defaulting.

No numeric custom zone or wholesale enum migration without a caller.
Versioning remained pre-release; this entry did not bump the placeholder minor version.

## 0079. A rounded clip is an offscreen pass, not a rounded scissor

1. Render children offscreen, composite through the rounded path, then paint the border; keep the
   recursive display-list group.
2. Reject rounded-scissor intersection: femtovg's single rounded rect cannot represent it; the pill
   test leaked 8% along a straight edge.
3. Radius alone does not enable the pass; Box remains default; childless clips need no group.

Hit-testing remains rectangular. Allocate/free the target per repaint after consuming draws; a
size-keyed pool waits for a high-frequency caller.

## 0080. The battery comes from UPower, not sysfs

Replace the sysfs/udev source and ambiguous charging boolean with UPower.

1. Read DisplayDevice state names, presence and estimates in one snapshot. Presence requires battery
   type and IsPresent; unknown states stay Unknown; zero estimates become nil.
2. No sysfs fallback: it misses observed capacity changes and cannot supply equivalent estimates or
   pending-charge states;
   missing UPower yields no data, not a fabricated answer.

Capacity fell 69 to 65 with zero power-supply uevents while UPower tracked it. No speculative 0% glitch
filter or charge-threshold field. Brightness's verified udev path stays.

## 0081. The stubs are checked against the config, not just parsed

Check real configs against Lua stubs. A probe found 21 missing useful Signal unions; add them while
preserving structural restrictions.

Sample every declared type through a real scene apply for engine-rejected promises; language-server
checks catch omissions exercised by real configs. Check lua-meta separately so library diagnostics
cannot be suppressed; use LuaCATS prose markers on return annotations.

Reject generating types from the current parser layer: it relocates hand-written claims rather than
deriving them. Language-server checking is optional when absent, but the skip is explicit.
Superseded in part by ADR-0210: a missing language server fails the gate.

## 0082. `obelisk.network` is subscribed to the association, not just to the scan

1. Connectivity comes from PrimaryConnection, not AP identity; AP lists cannot describe wired routes,
   radio power or DHCP progress.
2. Subscribe to association/device/manager changes, not only scans; a 90-second association emitted no
   old scan wakeups.
3. Reduce all sources through one Changed event and full state rebuild.
4. SSID names the association; connected names the default-route result; wired default wins.
5. Ethernet enabled reports activation state, so disconnect has read-back, not carrier.
6. Property-stream cache hydration supplies startup state; avoid a duplicate explicit read.
7. Watch associated-AP strength; retarget/abort on association changes. Measured 26 versus 76 events over
   180 seconds did not justify debounce.
8. Retain AP proxies across rebuilds: 11.25 to 0.84 ms at ten APs. Sort connected AP before top-20 so
   a weak active connection survives.

Multi-adapter selection and hotplug discovery remained unbuilt.

Amendment to decision 8: the retained proxies cached through `PropertiesChanged`, so every in-range
AP's strength woke the Supervisor, the traffic decision 7 avoided. Each AP's last uncached `GetAll`
is retained instead, re-read for the associated AP on every rebuild and for all after a scan.

## 0083. `network:connect` reuses a saved profile, and the AP order is deterministic

1. Reuse saved SSID profiles with ActivateConnection; create only unknown profiles. Unconditional
   creation produced duplicate UUIDs per rejoin.
2. Update a retyped password without deleting/recreating settings. Skip enterprise updates: GetSettings
   omits secrets; a proper secret agent is required.
3. Break equal-strength AP ties by SSID instead of HashMap order.
4. Reject signal-tier ordering: neighbours held strength between scans; associated AP was already pinned.

Association failure reporting remained missing until ADR-0084.

## 0084. A connect attempt reports its own outcome

1. Carry connecting_ssid and connect_error in snapshots as remembered attempt state across re-derivation.
2. Observe the activation object's StateChanged verdict, then read current state; a failure in that gap
   loses its reason, not completion.
3. Hand-write only the broken Active proxy: its dependency subscribed to lowercase state_changed, which
   NM never emitted. Keep the proxy crate elsewhere.
4. Accept replacements; discard verdicts for a no-longer-current SSID.
5. Saved networks activate without a new secret; unknown-network prompting remains separate policy work.
6. Report the attempt in the example panel header, not every AP row.

The 45-second timeout backstops completion; it does not poll.

## 0085. The Wi-Fi password prompt, and what it cost to give a popup the keyboard

1. Supervisor publishes password_ssid only for new secured connections needing input. Saved/open networks
   proceed; hidden/unknown security prompts.
2. Cancellation is idempotent and centralized on panel close, without clearing unrelated errors.
3. Keyboard focus includes shown child popups, allowing one secure field in the scope.
4. Originally claim focus before mapping the popup; changing focus on the mapped parent
   broke its grab. ADR-0087
   supersedes this bar-wide workaround.
5. Arm a newly visible sole secure field when focus exists, but never steal an explicitly selected field.
   Amended: revealing the field takes the keys from a selected one; enabling a shown field does not.

ADR-0087 puts this prompt on its own focused surface; popup focus-scope behavior remains useful.
Passwords never reach Lua callbacks.

## 0086. `lua-meta` types nothing unless a signal is `userdata`

1. Lua-language-server 3.19.1 treated class unions as arbitrary tables. Use userdata via Bound for
   signal-valued property unions.
2. Define generic Signal methods as fields so callback payloads bind; chains beyond one hop and computed
   callbacks remain weakly typed.
3. Promote mismatch diagnostics from Hint to checked severity in repo and generated configs.
4. Find the editor-bundled language server when absent from PATH; retain diagnostics instead of requiring
   an unrequested JSON report.

Lua any, permissive classes and list callback inference remain limits; runtime parsers are the gate.

## 0087. The panel host is a layer surface, and a staged layer request needs its own commit

1. Make the example host a layer panel with a full-size outside-click catcher under the card; respect
   the bar's exclusive area so bar clicks remain reachable.
2. Claim keyboard only while the password prompt needs it; restore the bar to None.
3. Replace popup SlideX with config clamping; retain the single-output assumption.
4. Commit changed layer-shell state when mapped and non-candidate. Paint deduplication may skip swaps,
   leaving nonvisual focus/margin/size/exclusive changes pending.
5. Centralize panel toggle and prompt cancellation; popup dismissal is no second writer.

Supersedes ADR-0085's popup-driven bar-wide keyboard claim.

## 0088. Hiding a `panel` destroys it, because the layer-shell re-map is not honoured

Amends ADR-0038: protocol-correct remapping failed on tested niri despite configure, acknowledgment and
fresh buffers. Cache, timing and missing-state-commit explanations were ruled out.

1. Hiding destroys child popups, EGL resources and role objects; showing rebuilds them.
2. A never-mapped hidden startup panel remains created for presentation staging; distinguish it from a
   previously destroyed panel.
3. Revalidate size/anchor constraints on every show because signals can change while hidden.

Accept per-toggle allocation and configure latency; reusing an object that never reappears is worse.

## 0089. A `text` can wrap, and an unwrapped one now measures the line it draws

1. Shaping returns shared visual lines. Slice by min/max glyph cluster bounds; LayoutRun.text repeats
   the original paragraph and visual-order glyphs may be bidi.
2. Wrap is opt-in; None measures without a width so reserved height matches single-line painting.
3. Absent/zero max_lines means unlimited; negatives error.
4. Elide the last retained line using remaining text, not only that line; rejoined dropped lines may
   collapse whitespace inside an already-truncated remainder.
5. Break lines after sizing, then paint one at a time; femtovg does not break lines.

No hyphenation or separate character-wrap mode. The unscaled HiDPI font-size defect remains disclosed,
awaiting hardware verification.

## 0090. A notification's actions are kept, and a config can invoke one

1. Store typed actions; separate default activation and inline reply from visible rows.
2. Action icons are theme names; reject path separators to prevent arbitrary file display.
3. Accept only keys the sender declared.
4. Invocation closes unless resident; emit the corresponding close signal.
5. Cap at eight actions with 64-byte UTF-8-safe labels.

Reply-placeholder metadata waited for the then-unimplemented ordinary input path.

## 0091. The attached picture and the sending application's icon are two fields

1. Split attachment image_path from sender app_icon; remove the competing precedence chain.
2. Carry bare sender theme names to the Renderer; validate paths through trusted roots.
3. Any slash makes a path candidate; is_absolute alone allows relative traversal as a theme name.
4. Rename old icon_path without an alias before release.

Desktop-entry metadata was deferred until a consumer needed it.

## 0092. An ordinary `textfield` reads the keyboard too, because text-input-v3 types nothing

Supersedes ADR-0027 decision 3.

1. Ordinary and secure fields read keyboard/xkb; text-input alone delivered nothing without an IME.
2. Composition, dead keys and compose sequences remain unsupported; later text-input integration may
   augment raw keys when an input method exists.
3. Plain fields initially require a click, without secure-field sole-target auto-arming.
4. Address plain focus by surface/rect; exclude secure nodes from plain paint. Retained NodeId is an
   upgrade; rect matching alone could expose plaintext on a password field.
5. Change/submit callbacks receive full text. Submit empties but keeps focus; Escape originally clears
   without dropping focus.
6. Do not focus a field with no usable destination/callback.
7. A textfield press arms no ancestor button click; reply entry cannot activate its card.

Plain draft state stays outside the retained tree; input repaints without forcing scene resolution.

Amendment (2026-10-06, decision 7): a right or middle press on a plain field calls the field's own
`on_press` and `on_click`, never an ancestor's and never `submit`, so a field can carry a context
menu. It focuses the field and keeps a selection it lands in, for `:cut()` and `:copy()`. Left
presses and masked fields still reach no Lua.

## 0093. A notification carries when it arrived, because nothing else can work it out

1. Record arrival in epoch seconds, using system.time's helper and units.
2. Use wall time for human-readable age; clock adjustments can change it. No second monotonic field.
3. Replacement content gets a fresh timestamp when its ID is reused.
4. Set it when Notify assembles content, not on snapshot push.

Config maps cannot safely record arrivals, and reload would misdate existing entries. Do not publish a
fixed expiry deadline when holds can move it.

## 0094. Expiry is held off by a deadline, not paused by a flag

1. Hold expiry for a self-releasing duration; zero releases early; activity renews it without matching
   resume from a disappearing config process.
2. Clamp holds to five minutes.
3. Hold globally, not by notification ID.
4. Preserve remaining countdown; do not restart or immediately expire it on release.
5. Keep one task per notification and add a watch-driven hold, not a second shared deadline registry.
6. Do not publish hold state to Lua; log transitions.
7. Use tokio time for deterministic paused-clock tests.

Typing could renew holds immediately; resting-pointer holds still needed a hover callback.

## 0095. `on_hover`, because a config could see a hover but not act on one

1. Fire callbacks only on hover-synchronization boundary changes.
2. Require a named hover slot on the same node. Rect/position identity can transfer state to a
   replacement node; an inert callback is an error, not a fallback.
3. Pass only the boolean; hover_rect supplies geometry.
4. Log callback errors without aborting a working scene.

Live expiry-hold tests closed ADR-0094's resting-pointer case; a callback without a slot fails
reload.



## 0096. A theme name in `image-path` is the application's icon, not a picture

1. A bare theme name in image-path feeds sender app_icon, not the attachment.
2. Keep image_path as an existing absolute picture path; mixing forms restores the ambiguity.
3. Positional app_icon takes precedence.
4. Any slash makes a path candidate; validate it as trusted. Relative traversal is not a theme name.

Separate picture/icon rendering and notify-send's hinted theme icon are the supported forms.

## 0097. The notification card, and the four things the config had to decide itself

Share one notification-card component between popup and history.

1. Initially group by app_name and order by newest content; desktop-entry identity was deferred.
2. One hover region owns the stack's expiry hold; per-card leave/enter ordering could release a
   sibling's renewed hold.
3. Reply requests focus before showing the field; mapping notifications must not steal focus.
4. Card activation invokes the sender's default action, otherwise dismisses.

Suppress popup overlap while history is open. Keep expansion in bounded shared tables, not a named signal
per arriving app. Rich spans and animations were unavailable.

## 0098. A popup is retired, not hidden, and the config is what remembers

1. Config owns a seen-set; retirement is presentation, not notification removal.
2. Key by ID and timestamp so replacement content can pop up again.
3. Mark on history open/close, including arrivals while history is visible.
4. Replace the set with the current feed rather than merge forever.

Keep overlap suppression while history is open. The card's X still dismisses from history; changing that
behavior was left for discussion.

## 0099. `ResolvedNode` carries its `NodeId`, and a plain field's focus is keyed on it

1. Carry retained NodeId into resolved nodes; plain focus survives movement and inserted siblings.
2. It is scene-wide engine identity, not the parent-scoped config ID hint.
3. Require ordinary input; secure_submit can be added without changing identity.
4. Keep rect-based click arming: cancelled click differs from invisibly retained typing.

## 0100. Expiry retires a notification from the popup; it no longer removes it

1. Expiry flags the existing queue entry rather than removing history or creating a second list.
2. Still notify the sender of closure at expiry; later history actions may reach a sender that forgot the
   ID.
3. Transient entries are removed on expiry.
4. Repeated or stale-incarnation expiry is a no-op.
5. Keep the 100-entry queue and 20-entry feed cap.
   Amended 2026-11-20: raised to a 1000-entry queue and a 200-entry feed for longer history; the feed is still
   resent whole on each change.
6. Replacements reset expired and receive a new timer.

Popup config filters expired entries; history appearance and X-button retirement remain config work.

Amendment, ADR-0437: point 2 is reversed. Expiry closes only a transient entry.

## 0101. `desktop_entry` and `reply_placeholder` are carried from their hints

1. Carry desktop_entry for grouping/application lookup, capped at 128 bytes; reject slashes.
   Unknown IDs miss and use config fallback.
2. Carry the KDE reply placeholder, capped like a button label; empty is absent.

Both fields support existing consumers, not speculative metadata completeness.

## 0102. `textfield` gains `on_cancel`, and Escape gives the field up when it is declared

1. Add ordinary-field on_cancel; it does not make an unreadable field focusable.
2. Escape clears the draft, emits changed-empty when needed, drops focus, then calls cancel; empty still
   cancels.
3. Without the callback, preserve clear-and-stay behavior.
4. Do not introduce a general key event or bare-surface Escape handling.

Secure-field behavior is unchanged. Live reply cancellation removed the row and released keyboard focus.

Amendment (#146): decision 2 also clears control focus, so `focused(name)` turns false at the Escape,
and the cancelled field is not re-armed by `autofocus` until its surface's next keyboard `enter`, its
panel's `keyboard_interactivity` turning on, an upkeep finding another autofocus field or none in its
scope, or its surface or node going away. On an `on_demand` panel autofocus used to take the keys back
at once. Rejected: stopping typing as a press elsewhere does (a hidden field stays held after it shows
again) and clearing only on `enter` (a reopened launcher would need a click).

## 0103. `applications:open_url(url)`, so a link in a notification body can be opened

1. Add open_url to applications via detached xdg-open, not generation-owned process.run.
2. Allow only http, https and mailto. Reject local files and application-specific schemes from untrusted
   notification text unless a concrete future use justifies them.
3. Reject whitespace/control characters and URLs >=2048 bytes.
4. Refuse invalid input; do not sanitize it.

Config decides which affordance calls the action.

## 0104. `text.content` takes styled runs, drawn in the family's own bold and italic faces

1. Accept styled text runs beside strings; reject image spans rather than ignore them.
2. Represent runs as byte ranges over joined text so wrapping/elision can rebase styles. The ellipsis
   inherits the replaced character's style.
3. Send only measurement-affecting bold/italic ranges to shaping; color/underline share cached metrics.
4. Resolve primary-family variants once; fallbacks and missing variants remain regular in measure/paint.
5. Track faces, not just files, so collection face indices and weights agree across renderers.
6. Paint styled segments with accumulated measured advances and explicit underlines.
7. Multiply run color by opacity like the node foreground.

Tests cover parser, wrap/elision ranges and shaping/paint width agreement; hyperlink activation was
separate.

Amended by 0211: paint draws cosmic-text's glyphs, so a styled run's face comes with its glyphs and
no width agreement is left to test.

## 0105. The notification config pass: what the four Rust changes let the cards do

Config-only use of ADR-0100 through ADR-0104.

1. Preserve text styles and inline images; provide URL buttons while glyph hit-testing is absent.
2. Group by desktop ID with app-name fallback and installed metadata; omit transients from history.
3. Order critical, newest, then key for deterministic ties.
4. Derive urgency borders from the group's newest entry.
5. Render offered action icons.
6. Wire DND to backend sound suppression and config popup filtering, with critical bypass.
7. Suppress popups while locked without marking them seen; expired pings remain retired on unlock.
8. Section and date history rather than showing only relative ages.

X still dismisses; launcher overlap and animation remain unchanged.

## 0106. A press on a link's own words opens it: `href` on a run, `on_link` on `text`

1. Carry href on runs and report it through text.on_link; URL-opening policy remains Lua-owned.
2. Share segment splitting with painting and rederive hit geometry through cached shaping. Measure/paint
   divergence tests bound the difference to 2%.
3. A hit link wins over ancestor buttons; ordinary words remain transparent to them.
4. Release must match the armed href and paragraph rect.

Keep URL buttons for links elided from the text.

Amended by 0211: hit-testing reads the glyphs paint draws instead of re-measuring segments.

## 0107. The pointer takes a shape over what it is on: `cursor` on every node, a default in Rust

1. Accept CSS cursor names on every node; reject unknown names.
2. Defaults follow behavior: clickable links/buttons pointer, fields text, otherwise arrow.
3. Walk innermost first; explicit cursor overrides its default, not deeper children.
4. Use SCTK ThemedPointer for cursor-shape protocol with XCursor/shm fallback. Send on changes and
   reset on leave because shapes belong to enter serials.

The extra hit walk and link measurement cost were not measured.

## 0108. A reply's keyboard is on demand, and a plain field keeps its draft while it exists

1. Replies request OnDemand, not Exclusive; network prompts retain Exclusive with outside-click close.
2. Keep a plain draft while its node lives, separate from focus. Losing focus hides the caret but
   preserves text; removal/cancel clears it.
3. Suppress ancestor clicks only for presses landing on a field, not whenever a draft exists.
4. Request keyboard only for a feed reply, not a stale reply ID.
5. Disable card activation while replying; explicit X still works.

Empty popup space still claimed input/focus; narrowing that region remained deferred.

## 0109. The reply field is always there, the keyboard is asked for on hover, and the input region is what is drawn

1. Always draw reply fields; remove Reply-button state. Stamp drafts by card so another card's Send
   cannot submit them.
2. Request OnDemand on hover or with a valid draft; tested niri acquires keyboard on click. Network
   prompts remain Exclusive.
3. Recurse through transparent containers. Claim painted content and intentional invisible click
   handlers, not empty layout boxes.
4. Disable body activation while a draft is pending, not on an obsolete open flag.

A focus property alone would not acquire the compositor keyboard and was rejected.

## 0110. A panel is as tall as its content, up to a cap: `max_width`/`max_height`, and the host card centres under its indicator

1. Add numeric max_width/max_height, 0–8192, for content-sized nodes. Capped content leaves a scroll
   remainder; fixed/Fill sizing stayed separate.
2. Let the example host card size to content and cap each list instead of fixed panel heights.
3. Center beneath the triggering indicator, then clamp inside screen edges in Lua.
4. Recompose network/Bluetooth panels from Lua controls. Empty Bluetooth names fall back to MAC because
   empty strings are truthy.

Hidden-network entry, IP display, sectioning, visibility and codec controls were not all copied;
omissions stayed config scope, not proof of framework gaps.

## 0111. A flex item's cross-axis minimum is `auto`, because taffy 0.14 adds the container's margin to it

1. Use auto for flex-item cross-axis minimum, zero on main and stacking axes. This avoids taffy 0.14
   adding the container's margin to an explicit child minimum. A standalone reproduction and
   anchored
   notification-card test justify the mapping, not a fork.
2. Add opt-in per-instance layout dumps for comparing session geometry with test assumptions.

The card was measured at its 1521 px left margin rather than 378 px content width, underestimating
wrapped height by 13.2 px. Fixed upstream by DioxusLabs/taffy#1081 (open); once it ships, drop
the cross-axis `auto` mapping and restore a zero minimum on every axis.

## 0112. A launcher's four missing primitives: `autofocus`, `on_navigate`, `scroll:reveal`, and `obelisk set`

1. Autofocus arms an ordinary field on a live focused surface when nothing owns typing. It opens empty;
   multiple candidates choose document order, unlike secure-target refusal.
2. Navigation callbacks receive up/down/page_up/page_down/tab/backtab without editing the draft; repeats
   work. This is not a general key handler.
3. Scroll reveal makes one-shot minimum movement to show a child, then normal clamping; later wheel input
   can change selection.
4. Carry application Comment for subtitles/search; localization, Keywords and GenericName stay out.
5. External set/toggle forwards named-state writes to the authoritative generation. Parse JSON or a
   string; reject undeclared state and nonboolean toggles. No arbitrary function IPC.
6. The example launcher becomes a keyboard-owning layer panel. Calculator/currency copy waits for
   clipboard support; web opening exists.

Same-day amendment:

7. Hover callbacks fire for Enter/Motion/Leave crossings, not layout movement under a resting pointer.
8. Refresh hover signals silently after layout at the remembered pointer position.
9. Every autofocus arm emits an empty change callback, allowing selection/scroll reset when empty.
10. Two-stage Escape is config policy: clear first, close when empty.

Later amendment, reversing half of decision 4:

11. Carry `GenericName` and `Keywords` as well, unlocalized like `Name`. They are the only place an
    entry says what it is in the user's words: "text editor" is Zed's `GenericName`, "image" one of
    GIMP's `Keywords`, and neither word is in those entries' name or comment. `Keywords` arrives
    split on `;` rather than raw.

`Categories` still stays out. It is a menu taxonomy (`TextEditor;Development;IDE`), so searching it
makes "ide" hit every IDE-adjacent entry. That is noise, not recall. Localization stays out as
decision 4 left it.

Later amendment, refining decisions 7 and 8:

12. The `hover` signal was `on_hover`'s only record of the previous answer, so decision 8's silent
    layout write erased the edge: after layout slid a node under or off a still pointer, the next
    motion fired nothing until the pointer left and came back. Each hover signal now also keeps the
    last pointer event's answer (`Signal::pointer_crossed`), which only Enter, Motion, Leave and
    surface teardown update, and `on_hover` fires when that answer changes. Layout still writes the
    signal silently and a still pointer still never fires; the next motion reports the crossing
    layout made, and its `on_hover(true)` reads the `hover_rect` the layout write left.
Amended by #120: a panel whose bound `keyboard_interactivity` turns on from `"none"` gets no
`wl_keyboard.enter` on Hyprland, so on that edge its shown autofocus field arms in the panel's own
scope under the same conditions `enter` checks. The caret, text-input and control focus
(`focused(name)`) still wait for the keyboard; `focused()` reading true for one turn before that is
#130.
Amended by #130: an autofocus armed by `keyboard_interactivity` turning on, while no surface here
holds the keyboard, keeps control focus in its panel's scope. The hold ends on `enter`, on
`keyboard_interactivity` returning to `"none"`, or when the panel is destroyed. Only the prune
widens; key routing, accessibility, the outline and typing stay gated on the keyboard. Hyprland,
niri, sway and river focus an `on_demand` layer only at map, so after such a flip typed keys still
go to the focused app (#132), and clicking into another app does not end the hold. Rejected:
widening `keyboard_focus_scope()`, which would move accessibility focus and send another surface's
keys to the launcher.
Amended by #132: a mapped panel whose `keyboard_interactivity` turns from `"none"` to `"on_demand"`
is destroyed and rebuilt through the `visible` hide and show path, so the compositor can focus it at
map. Whether the keyboard follows is the compositor's call (sway: `"top"` and `"overlay"` only;
Hyprland: not under a pointer constraint). Where it does, a field typing in another panel keeps its
draft. No instance is rebuilt while the panel reserves a zone above 0 (windows would move twice),
while any instance is under the pointer (a mode bound to the panel's own hover rebuilt in a loop),
or while a popup under any instance is shown or opening; popups are matched by their live attachment
or the parent their resolved tree names. Cost: a flip made while the pointer rests on the panel, a
click inside it included, gets the keyboard on the next click. Rejected: carrying hover across the
rebuild (no leave comes for a surface we destroy and no enter on the replacement is guaranteed, so
hover could stick), going through `"exclusive"` and back (niri sends `leave` on the way back), and
`hyprland_focus_grab_v1` (one compositor). A popup opening on a later pass while the replacement
awaits its first configure is #136.

## 0113. What a code review is worth: four fixes out of two hundred findings, and the two that were the review's own doc drift

Verify review claims against behavior, not finding counts.

1. Link the pacman local database instead of copying roughly 1500 package directories per check.
   Require a real directory; accept the concurrent-install window of checkupdates.
2. Let the consuming module configure sysinfo; unused temperatures stay dormant. Periodic update checks
   were initially explicit config policy.
3. Widen stubs to accepted scalar edges, border colors/signals, list arrays and optional offsets.
4. Correct integer output-scale documentation and remove config's second geometry division.

Also fix the starter's nil-before-hydration clock access.

Same-day amendment, retaining the original decision numbers:

11. Run update checks when due, including first startup; reload inside the interval must not restart an
    hour-long delay.
12. Remove direct install from the bar badge. Put installation beside a package list and deliberate
    confirmation, not behind a nil-sensitive count guard.
13. Add manual check, live checking state, exit code, last 200 log lines and failure count. Keep the
    privileged install command fixed; interpretation, thresholds and dismissal are Lua policy.
14. Add scalar system-state writes through temp/rename and namespaced keys. Remembered checked_at seeds
   but never overrides fresher checks. Automatic persistence still needed a push hook. Later
   amendment
   (2026-09-06): the package list seeds beside checked_at under the same rule and is ignored without
   it.
   Skipping the first check with an empty list read as "up to date" for the rest of the hour; the
   mirror
    never had the gap because its list lives in the persisted state object.
15. Build the update panel in Lua. No spinner or copy-log without animation/clipboard support; reuse
    the existing action-button pattern.

## 0114. `polkit` joins the roster, and the agent holds its reply until the prompt is answered

1. Put Polkit prompt state and cancel in the roster, retaining secure-target lazy startup.
2. Hold BeginAuthentication's reply until success/cancellation; returning early means failure.
3. Reject concurrent challenges rather than inventing a queue before needed.
4. Wrong passwords keep the prompt open; PAM owns lockout policy.
5. Use Polkit's setuid helper for authentication/response. The unprivileged lock worker cannot call the
   root-only response method; it remains the lock path.
6. A submit button sends the scope's armed native secret on release, without exposing it to Lua.
7. Destroyed surfaces clear focus and cannot auto-arm; the compositor owes no leave for them.
8. Clicking non-fields preserves secure focus; another field, leave or unmap still scrubs it.

Later amendment (2026-09-13), changing how decision 5 reaches the helper:

9. Reach the helper only through `/run/polkit/agent-helper.socket`. Arch's polkit 127 ships the helper
   without setuid, so spawning it fails unless someone runs `chmod 4755`. No spawn fallback.

Masked Escape-to-cancel, multibyte mask support and interactive prompt metadata were not implemented.

## 0115. A capability push can run a handler: `on_change`, and the five things it unblocked

1. Capability on_change runs after each pushed value, before layout, with current/previous. It may act;
   derived maps remain pure and rollbackable.
2. Deliver every push; Lua defines thresholds and edge comparisons.
3. Clear handlers before re-evaluation to prevent accumulation. During topology handoff, old and candidate
   handlers may briefly both fire.
4. Budget each handler at 5 ms; log failure and continue without undoing the value.
5. Config uses pushes for power notifications/actions, persisted check times and package announcements.
6. Share battery thresholds between pills and notifications.
7. Hold a spurious zero battery reading on mains after nonzero; pass genuine draining zero.
8. Drive OSD from state changes, including external commands, not only bar clicks. Lower-priority entries
   drop while a higher one is visible; equal/higher replace it.

Actionable update notifications, timer-based dedupe and OSDs without backend facts remained out of scope.

**Amendment: Renderer-sourced members.** `mantle.screens` and `mantle.rescue` take `on_change` too, so a
config can prune per-output state when a monitor leaves. They reuse the capability member; their
`invoke` reaches the Supervisor as an unknown name, which it drops. A screen change runs the old
evaluation's handlers before the re-evaluation it triggers clears them.

Amendment, ADR-0441: a failed evaluation puts the handlers decision 3 cleared back.

Amendment, ADR-0444: decision 3's handlers are set aside before a re-evaluation and go only once it applies.

## 0116. Pointer drags and wheels on a button, and the microphone's volume

1. Buttons receive left-drag start/move/end with local unclamped pointer coordinates. Hold through
   release/leave; field presses do not drag. An inside release may still click after drag end.
2. Wheel callbacks receive vertical fractional notches, positive for increase. The innermost wheel
   handler or scroll container wins, with no chaining.
3. Drag/wheel handlers make invisible button boxes input-active.
4. Add default-source volume/mute and matching actions through the shared device write path.
5. Carry PipeWire device icon hints without resolving them in the Supervisor.
6. Retain volume's 0–1 clamp; no 150% headroom.
7. Implement quantized sliders and device/app controls in Lua, committing held drag values on release.

A brief old-snapshot snap-back remains possible. Microphone OSD and deeper app-icon lookup were not built.

Amendment to decision 2: notches come from `value120` when the compositor sends it, and from
pixels only without it (touchpads). Hyprland sends both, and its ~15px per notch arrived as 0.385.

Amendment to decision 6: output volume reads and writes up to 1.5 with channel balance kept, and the
default sink is written back to 1.5 when another client raises it past.

Amendment to decision 4: `set_balance` and `balance` pan the default output on the same write path;
the louder side keeps its level and never passes the cap.

Amended by ADR-0295: drags and wheels go to any node kind; `button` is removed.

Amendment: `on_drag` hears the newest motion once a turn, never merged across other input, and a second call in
a turn lays out first. Each motion used to be measured in the same old box, so a handler that adds movement up
counted it twice. Laying out between motions instead makes the queue grow at 1000 events a second.

## 0117. A workspace knows whether it is empty and what runs on it

1. Add populated and one representative app ID per workspace: focused window, else lowest window
   ID; absent IDs remain absent; reduction stays compositor-neutral.
2. No per-workspace window list; a switcher is a separate caller.
3. Example strip collapses on row hover and resolves installed icons, otherwise shows numbers.

A populated window without app ID remains populated. No width animation or opacity fade.

Amendment, ADR-0247: decision 2's rejected list now exists as `windows`, a separate capability
keyed by `workspace_id` rather than a nested per-workspace field.

## 0118. `workspaces` speaks Hyprland, as a module behind the same publisher

1. Add a Hyprland module behind the publisher and exhaustive dispatch, no trait; documented IPC and
   synthetic fixtures, not live captures.
2. Re-read workspace/monitor/client/active-window JSON on relevant event-socket lines through direct
   command sockets, not four subprocesses; coalescing waits for measurement.
3. Regular workspace number is both ID and index; nonpositive and special IDs were initially omitted;
   specials are now published separately.
4. Active/focused follow monitor state; activewindow replaces stale focus history; representative app
   uses focus order.
5. Share socket-path resolution with keyboard and fix both callers' missing leading dots.

Deferred: padding, specials, fullscreen and compositor metadata.

## 0119. What one compositor has and the other does not is an absent key

1. Unsupported features are absent keys, not a supports table. Empty means supported without entries.
2. Specials are top-level, name-keyed, with optional shown-on output, not in regular lists.
3. Publish compositor name so Lua can choose policy, such as Hyprland padding.
4. Toggle specials by name on Hyprland; niri logs unsupported calls.
5. The example draws specials separately without a dynamic per-entry tooltip.

No overview or urgency without a consumer. Synthetic slots stay out of backend facts. Hyprland is
documented-IPC-only, not live-tested.

## 0120. A watched folder is a capability, `obelisk.files`

1. Watch requested folders in Supervisor, not blocking Lua reads or parsed ls output.
2. Key by requested path with trailing slashes removed; readiness/errors are per folder.
3. List one level of nonhidden files, filter extensions, sort case-insensitively.
4. Same-filter watches reuse/replay; changed filters replace. Unwatch aborts/removes the key.
5. Debounce settled writes for 200 ms using CLOSE_WRITE, not chunk-level MODIFY. Self deletion/
   movement reports a final result once then stops; defer reappearance tracking.

No user-state overload or unnecessary stat fields; application indexing keeps explicit refresh.

## 0121. A `panel` or `lock` may build its child per output

1. Panel/lock child functions receive the connector at per-instance apply, where output identity is
   known.
2. Invoke every pass and reconcile like list items; named state survives by key.
3. Nil yields an empty instance.
4. Evaluation probes use the fake connector PROBE.

Reject window/popup functions, which lack fixed output, and a global output signal with ambiguous
per-instance meaning. Config implements per-output wallpaper/persistence.

Amended by ADR-0270: decision 2's function runs again only when its root resolves again.

## 0122. Images decode to their box, and off the frame through the thumbnail cache when asked

1. Downscale raster textures to cover the physical box, never upscale storage; include box in every
   image cache key.
2. Opt-in async uses up to four workers and paints empty until completion; upload on the GL thread
   and invalidate lists naming completed files. Inline remains default for complete first frames.
3. Async work uses/writes freedesktop thumbnail cache, validates source mtime/URI, and writes
   private temp files followed by rename.
4. Enable WebP decoding.

No fail-directory cache, shared repository, byte budget or crossfade; no transient inline spools as
user thumbnails or redundant switch.

Amended by ADR-0317: rasters downscale through `fast_image_resize`'s bilinear filter, not `image`'s
`thumbnail`.

## 0123. Idle textures have a byte budget, and the allocator's mmap threshold is pinned

1. Evict least-recently-used unshown textures above a 16 MB idle budget. Pin displayed images;
   oversized working sets stay over budget rather than thrash; icons are not pinned.
   Six wallpaper changes used 79 instead of 123 MB GPU memory without continued growth.
2. Pin glibc's mmap threshold at 1 MB rather than raise its adaptive threshold, so freed decode
   buffers return to the kernel instead of stranding future buffers on the heap. Heap stayed near
   23 MB instead of 64 MB.

Do not shrink displayed wallpaper textures, change the Supervisor allocator or hide decode peaks.
Streaming downscale remains an upgrade if peak memory matters.

## 0124. A hidden subtree is frozen, the loop wakes on an fd, and an idle turn does nothing

1. Freeze hidden subtrees without retiring identity/geometry. Skip child resolution, list expansion
   and measurement; preserve hover clearing.
2. Block on Wayland and eventfd, not a 15 ms timer. Frames, decode results, socket termination and
   Supervisor disconnection wake the loop.
3. Run focus housekeeping only on relevant turns.
4. Use two Supervisor async workers, not one per CPU; blocking pool remains separate.

Measured debug idle cost fell 8% to 1.3% of a core and 64 to two wakeups/s; closed surfaces fell
from milliseconds to about 20 µs each. No per-surface dirtiness or streaming image decode without
further evidence.

## 0125. A panel shown in the turn that created it waits for its first configure

A kept but never-shown panel may lack first configure when a startup signal reveals it. Choose
AwaitingConfigure versus Mapped from the acknowledged configured size, specifically whether it is
still `(0, 0)`, not object existence.

The old path attached before acknowledgment and killed the Wayland connection. Fourteen clean boots
followed, versus three crashes in twelve. Leave the downstream EGL panic; root failure was a dead
connection.

## 0126. The release build is the optimisation, and `target-cpu=native` is not

Use the existing release profile. On one 1920×1200 output, debug versus release: first
frame 799 versus 198 ms, boot CPU 0.91 versus 0.12 s, picker CPU 0.73 versus 0.13 s, idle 1.6%
versus 0.4%, Renderer RSS 82.7 versus 69.4 MB, Supervisor RSS 38.2 versus 23.3 MB, binaries
238 versus 7 MB each.

Reject target-cpu=native: no measured gain beyond noise, less portable binaries. malloc_trim returned
none of the picker's retained 3.6 MB. No code change; profile already enabled LTO, one codegen unit,
aborting panics, stripping and overflow checks.

## 0127. The update check hands its pages back, and the rest of the memory is where it should be

Release steady state: 33.7 MiB Renderer plus 13.3 MiB Supervisor PSS on one output, within 50 MiB;
RSS overstated shared Mesa pages.

Trim glibc once after libalpm's blocking check releases roughly 52 MB parse data. Supervisor RSS
fell 84 to 32 MB three seconds after checking; legitimate 84 MB peak stays.

Reject forced Lua GC, which recovered only 93 KiB, and arena limiting, about 380 KiB PSS. Keep the
thumbnail budget. Wallpaper accounted for 27.5 MB of 41 MB GPU memory; profile the rest.

## 0128. The camera scan runs when a camera opens, not when PipeWire renames one

Allocation profiling found 3.2–4.7 MiB live Rust allocations in the Renderer's 16 MB heap; DHAT
required relaxing the CPU cap under emulation and never reached a steady GL frame.

Fix Supervisor camera-scan cadence. An fd scan consumed 19.4 MiB allocations and 37,364 readlinks
at boot; PipeWire name updates reran it. Scan device openers on startup/inotify only, then enrich
names from either source.

Idle never scanned continuously; this reduces redundant startup/event scans, not an idle leak.

## 0129. Measured against the mirror and against Noctalia, and what their renderer has that this one does not

Historical comparison on the same 1920×1200 machine, with both shells running during a 35.5-second
idle window: Quickshell/reference used 169.0 MB PSS plus 9.8 MB helpers, 214.2 MB GPU, 4.65% CPU
and 1.30% cava. Obelisk used 47.5 MB PSS, 51.5 MB GPU and 0.34% CPU. Not feature-identical: the
reference also ran a visualizer and animations.

The native Noctalia renderer supplied comparison ideas, not a rewrite. Obelisk shared one context and
used a byte-budgeted image cache. Dedicated shaders and in-process context recovery did not justify
replacing femtovg/process recovery without evidence.

Correction from ADR-0130: CachedLayer serves blur/backdrop scratch buffers, not general subtree
caching. Blur has no caller. Damage-region submission remains unmeasured.

## 0130. Noctalia read line by line: their animation model, and the two pieces of it this tree already has

Adopt animation's elapsed-time and idle-frame-loop rules, not an implementation here.

1. The animator is a scalar-setter collection, not a binding/property framework.
2. Derive progress from elapsed time since start, not callback deltas; sparse callbacks must not
   slow animation.
3. Arm compositor callbacks only while active; keep the chain alive without drawing when unchanged.
4. The declarative plugin layer cannot request arbitrary animations; native widgets own them, but
   Obelisk's config authors its UI.
5. Retained node identity and leases provide the lifetime basis; interpolation must survive
   reconciliation under that identity.

Reject arena limiting and background allocator machinery for unmeasured gains. Neither renderer
implemented general damage tracking. Correct ADR-0129's CachedLayer claim; binary sizes are
incomparable without shared dependencies.

ADR-0143 supersedes decision 5's lease assumption; retained node identity stays.

## 0131. What Noctalia has that is worth taking for memory, CPU and latency, measured

Measured release resolution: median 1.38 ms, p95 3.38 ms, max 5.48 ms over 62 samples. At 1.74 ms
mean, 60 resolves/s would consume 10.4% of a core before paint. Interpolate retained state and
repaint, not resolve Lua every frame.

Proposed work, not shipped by this entry:

1. Add an opt-in idle profiler with wake/work attribution and spin detection.
2. Use nonblocking EGL swap alongside compositor frame pacing when animation arrives.
3. Virtualize visible list rows plus overscan.
4. Investigate keeping alpha out of text raster keys.
5. Consider bounded shape-memo LRU if the working set outgrows the cap.

Reject unmeasured allocator changes, GL-state tricks absent from the reference, and a whole-run CPU
text cache over the GPU glyph atlas. ADR-0132 verifies/revises these proposals.

## 0132. Checking ADR-0131's five items against the tree, and building the two that survived

Verify ADR-0131; its survey is not implementation authority.

Item 4 is satisfied: glyph and shaping keys exclude color/alpha. Item 5 remains unjustified:
roughly twenty live text nodes do not warrant per-hit LRU bookkeeping for an approximately hourly
wholesale cache clear.

Item 3 needs viewport virtualization, not delegate memoization. Fifty tiles measured 0.916 ms versus
0.783 ms with literal children; delegate work is about 19%, remaining resolution/layout/measurement
about 81%.

Build items 1 and 2: opt-in idle profiler and swap interval zero per bound surface. Log refused swap
hints; retain fallback behavior. The profiler touches no clock when disabled.

Live idle windows showed about 17 resolves per ten seconds from clock/CPU/RAM schedules, not
spinning, at roughly 0.24–0.25% CPU. Nonblocking swap alone had no measured idle speed gain.

## 0133. `obelisk.battery` reads UPower uncached, because its wake-up races zbus's cache

1. Disable caching on DisplayDevice reads while keeping one whole-object subscription. A pre-refresh
   read compared equal, dropped the push and left state one event behind for minutes.
2. Five reads on infrequent changes cost less complexity than five property streams.
3. The power capability's cache-driven property streams remain unchanged (ordered correctly).

Live unplug/replug confirmed the fix; hardware latency was not the cause. A similar tray
custom-signal/cache risk remained unconfirmed and unfixed.

## 0134. `obelisk.updates` is a schedule with a package manager behind a trait, and says which one

1. Put manager-specific name, check, install, progress parsing and reboot detection behind a backend
   trait; the scheduler must not know pacman.
2. Detect executable availability in PATH once at capability start, not distribution branding.
3. Move pacman code and its libalpm allocator cleanup into that backend.
4. Publish optional package_manager so absence is a fact, not a path error.
5. Push initial state with no backend when no later scheduler event will arrive.
6. Refuse check/install without a backend; configure quietly no-ops.
7. Show the example indicator when supported; idle click checks for updates.

One backend exists. Do not invent untestable apt/dnf implementations; gain is ownership and
explicit unsupported-host behavior.

## 0135. An empty `textfield` shows its placeholder even with the keyboard, because `autofocus` made the alternative unreachable

1. An empty ordinary field shows its placeholder while focused, matching masked fields; autofocus
   cannot make the prompt unreachable.
2. Without a placeholder, retain the bare caret fallback. Nonempty draft/caret behavior is unchanged.

Reject per-config overlays and placeholder-plus-caret in identical ink. A distinct placeholder
color is the upgrade path, not hiding search prompts.

## 0136. Persistence is a JSON file the config names, and the framework names no path

1. Let Lua declare each store's absolute directory, filename and defaults; no framework-owned
   settings/state split or default file.
2. Reads are signals; writes update/push immediately; save one second after the last edit.
3. A storage capability owns files by joined path across generation swaps.
4. Defaults fill missing keys without overwriting existing values; removed defaults do not delete data.
5. Support nested JSON values; nil deletes.
6. Accept any user-writable absolute path, not a home-directory or extension sandbox.
7. Remove system.state/write_state and their fixed path; system becomes the clock.

Reject machine-written TOML, which loses comments, and a broad FileView clone without a caller.
Protocol/runtime files and interoperable thumbnail locations remain framework-owned.

Amended by ADR-0223: stores are watched, and a change on disk wins whole.
Amended by #60: a store's first read runs off the Supervisor loop, in `spawn_blocking`. Until it
lands the store is absent from `storage` pushes, so configs read their declared defaults, and
decision 2's writes are buffered instead of pushed. A watch event during the read marks the store
stale and the read repeats. On landing the buffered writes replay over the file as read and its
defaults, then the store pushes and saves; a disk change seen after landing wins whole (ADR-0223).
ponytail: a file rewritten faster than it reads never lands; upgrade: cap the retries, then land
and run one sync.
Amended by #112: `sync` checks whether a store is still loading before it reads the file, and
marks it stale instead of reading, so a read can no longer start before the landing and replace the
replayed writes after it. A write whose watch sync only starts after the landing still wins whole.

## 0137. Privacy reports every capture; telling a video from a song stays in Lua

1. Add microphone and screencast user lists beside cameras; share one user type.
2. Use the existing PipeWire connection's stream classes, not a second connection.
3. Publish only Running nodes; allocated but inactive browser streams are not capture.
4. Exclude sink-monitor capture from microphones by stream.capture.sink, not app names.
5. Carry all lists through one mixer channel to keep ordering consistent.
6. A missing camera watch must not terminate microphone/screencast reporting.
7. Publish MPRIS URL and desktop entry; Lua decides whether media is video.

Reject hardcoded video-app lists and unnecessary PipeWire link tracking. Portal-owned streams may
identify the portal, not the app. Direct compositor screencopy is invisible here; device mute and a
running capture stream are distinct facts.

## 0138. `loginctl lock-session` locks the screen; `loginctl unlock-session` does not unlock it

1. Subscribe to this logind session's Lock signal and route it through the guarded lock path.
2. Log/refuse Unlock; authentication remains required.
3. Serialize SetLockedHint updates from confirmed Renderer outcomes, matching the runtime marker.
4. Subscribe at boot, not after config reads.
5. Missing logind degrades with a diagnostic; native shell locking remains available.

Reject optional Lua lock-session compliance. Lock-before-suspend delay inhibition is separate work
requiring its own fd/window/subscription.

Amendment: decision 4's session lookup runs in its own task and retries, so a logind that does not answer
no longer holds the first Renderer (25 s a call). One stream of every session's signals opens before the
lookup and is always read, because zbus blocks the whole connection at 64 unread; each sender must own
logind's name. A lock asked for during the stall can arrive after an unlock and lock again, the safe way
round.

## 0139. A held logind idle inhibitor stops idle events, because Obelisk is the idle daemon

Amends ADR-0032: a session running its own idle daemon honors logind inhibitors.

1. Watch BlockInhibited and match idle as a complete colon-separated token.
2. Suppress threshold forwarding while idle is blocked.
3. Emit sorted Resumed events for previously announced idle thresholds when inhibition arrives.
4. Replay nothing on release; without an idle-state query, wait for the next idle period, not an
   invented restart time.
5. Watch independently of Wayland notify; logind failure leaves the gate open with a diagnostic.
6. Queue registrations before notify becomes live; clear queued/live entries together on reset.

Later amendment (2026-09-13), replacing decision 4 and closing ADR-0159's hole: record events under a
block and replay `Idled` on release for thresholds still idle, so countdowns start at release, as
mutter and PowerDevil restart theirs.

Initially reject roster promotion until a UI wants foreign-holder state; ADR-0141 supplies it.
Keep inhibitor polling and unrequested idle-hint policy out.

## 0140. The config's idle module runs one threshold and a clock, and its settings are a modal

Config-side idle policy over ADR-0139.

1. Register one one-second threshold and use the existing clock for editable delays; no unregister
   API safely replaces separate registrations.
2. Arm each stage after predecessors report done, timing from then. Unlocking unwinds later timers;
   a terminal stage cannot enable a successor. Validate order.
3. Rely on native inhibitor gating/resume, not duplicate Lua guards.
4. Separate settings/facts from clock-driven actions; centralize inhibition writes.
5. Show AC/battery settings together in a modal, not squeezed into a bar panel.
6. Draw equal-width stage chambers from their armed delay, not a cumulative timeline.
7. Default idle actions off so first launch cannot blank the display.
8. Cycle the small timeout list rather than build a combo-box.

Reject ignoring foreign inhibitors and leaking replacement registrations. Fullscreen inhibition on
niri remains unavailable without a backend fullscreen fact.

## 0141. `obelisk.idle` joins the roster, because there is idle state worth reading after all

Amends ADR-0032 and ADR-0139: the bar needs foreign-inhibitor state.

1. Add IdleState with inhibited plus external who/why holders, excluding the shell's hold.
2. Read ListInhibitors on BlockInhibited changes, not a timer; publish holder changes even when
   blocked stays true.
3. Keep bespoke threshold/inhibit methods beside capability read/change methods; each requests lazy
   startup.
4. Remove off-roster dispatch/start exceptions; retain hand-written callback stub signatures.
5. Replay current state on lazy start; a quiet machine must not leave the member nil.

Reject a boolean-only answer, double-reported local reasons, or a Renderer-local signal for
Supervisor-owned state.

## 0142. The icon spool moves out of `/dev/shm`, which is world-writable

Amends ADR-0031/0033: a UID-named directory under world-writable /dev/shm does not establish
ownership; precreated symlinks could redirect sweeping or PNG writes.

1. Move spools to the user's private runtime directory under obelisk/{subdir}.
2. Fall back only to /run/user/$UID, never /dev/shm. Missing storage degrades to no icon.
3. Keep removal's prefix check based on the same directory helper.

Reject extra shared-directory hardening and mtime sweeping when a private directory solves ownership.
This is a cross-user, not same-UID, threat.

Amended by ADR-0222: the spool is per instance directory, with no `/run/user/<uid>` fallback.

## 0143. Removed scene nodes need no lease without a holder

The retirement bag had no production holder; all three successful transaction paths drained it.
Remove the bag, per-node release protocol and child-first destruction requirement. Ownership drops
unmatched nodes; the rollback snapshot preserves the scene through admission and budget checks.
Supersedes lease clauses of ADR-0023, ADR-0045, ADR-0077 and ADR-0130; retain node identity and
deferred retention only for an actual animation or resource owner.

## 0144. A `text` node names its own font family, because per-glyph fallback cannot choose between two families that both have the glyph

`fonts { ... }` is one ordered chain; the codepoint picks the face. It cannot choose between
`CaskaydiaCove Nerd Font Propo` and `JetBrainsMono Nerd Font Mono`, both covering the private-use
icon block. Leading `Propo` wins over `Mono`; at the same `theme.icon.*` size its proportional icons
fill most of the em where `Mono` fits one cell.

Add `font = "<family>"` to `text`. It leads the declared chain, so CJK and emoji still resolve.
`fonts { ... }` remains default and fallback tail.

Use a family name, not fixed roles. An earlier draft added a second chain and `font = "Body" | "Icon"`,
mirroring `Theme.fontFamily` / `Theme.iconFontFamily`; every heading or monospaced face would need
another chain and enum variant. The icon pair remains `theme.icon_font`.

Resolve once lazily on the shaping worker through existing `fc-match` and `fontdb::Database`,
keeping one resolver as ADR-0043 decision 2 requires. Paint consumes exactly the face list it
produces, keeping measurement and painting on the same font set. On loaded-set changes, the worker
bumps a generation and `wayland::surface` re-registers faces with femtovg before drawing: one atomic
load per frame, sync only when a family first appears. Memoization makes an absent family cost one
`fc-match`, not one per measurement.

The family is part of the measurement cache key. A box measured in one family cannot serve another.

Do not validate at parse time. Parsing sees the property, not the loaded font set, which is not fixed
at parse time, and the engine cannot distinguish a typo from an uninstalled font. An unresolvable
family falls back to the declared chain and reports once on stderr, as `fonts { ... }` does for an
unanswered entry. Refuse an empty string, which reads as "no family named" with nothing to point at.
A named family never covers the declared chain, while the declared family covers every named one, so
text does not drift into an unrelated node's display font.

Amended by 0211: paint draws the face cosmic-text chose, and its fallback searches every loaded
family, so declared-chain text can draw a glyph from a named family's face, as measurement already did.

## 0145. `animate` is per-property tweening on the retained node, ticked by compositor frame callbacks, never by Lua

QML's `Behavior on width { NumberAnimation { duration; easing.type } }` is the model: 34
`Behavior on` blocks cover `color`, `opacity`, `width`, `x`, `border.color` and layout sizes;
`InOutQuad`/`OutCubic` run at 100-250 ms. Use retained structure:

1. A node names what eases: `animate = { width = 147, background = { duration = 147, easing =
   "OutCubic" } }`, possibly a nested signal. Allow numbers, `"NN%"` and colours; percent
   only meets percent. `"Fill"`, percent/number and edge-table pairs snap; other properties refuse.
   The first cut snapped every percent, leaving every meter's fill, the mirror's `FillBar`,
   unanimated; the amendment fixed that.
2. The tween lives on retained `ResolvedNode` state (ADR-0099, ADR-0130 decision 5): `properties`
   is displayed value; each `Tween` is its target. Changed targets start from retained screen value,
   resting or mid-flight. Unchanged targets survive ADR-0044 decision 2's re-resolve. First values
   are taken as-is, as QML does.
3. `Scene::tick` advances tweens and lays out retained maps with the same parsers, solver and
   frozen-when-hidden rule, but no signal read, item function or ID allocation. Resolve costs 1.4 ms
   release median before layout; retained relayout uses memoized measurements.
4. The compositor is the clock. `paint_surface` requests `wl_surface.frame` before commit only
   mid-tween; its callback sets a poll flag. Nothing is armed while still, so ADR-0124's
   timeout-free
   poll and ADR-0130 decision 3 hold. Progress is elapsed time since start, never frame deltas
   (ADR-0130 decision 2). Mid-tween surfaces commit unchanged lists because requests answer after
   commit.
5. Clamp overshooting easings such as `OutBack` to the property's legal range, so `width` easing to
   `0` never becomes negative. Default to `InOutQuad`, the reference's common easing, not QML's
   `Linear`.

Reject `animated(signal, spec)`: it resolves the whole scene in Lua per frame, as ADR-0131 measured.
Reject a per-frame Lua callback for the same reason and because config authors this UI, not native
widgets (ADR-0130 decision 4). Reject a generic timer; frame callbacks pace it.

Not built: exit animation (`visible = false` removes the node in the same pass; fade-out needs it to
outlive `visible` or a config timer, the roadmap's "exit-resource lifetime"), looping/indeterminate
motion, edge-table/per-edge tweens, and transforms (no `x`, `y`, `scale`; ADR-0149 added them). One
flag ticks the scene, so outputs at different refresh rates tick at the union rate. Tweens start from
ADR-0045's paired node, so id-less siblings ripple on removal; give them IDs or a `list` key. Hidden
subtree tweens freeze; thaw retargets them.

## 0146. Tweens are typed by value shape, enter from `from`, and exit under `delay(signal, ms)`, because the reference config's remaining motion was blocked by names, tables and the lack of a clock

ADR-0145 shipped a property-name list, snapped edge tables, and took first values as-is. The
remaining 34 `Behavior on` blocks exposed notification `x`, panel `y` as `margin`, OSD/panel fades
from nothing, and exit mapping. Qt Quick's design, with Quickshell adding only `EasingCurve` and a
render-loop hook, settled what to copy.

1. **Type by value, not by name.** Qt registers interpolators per `QVariant` type and `Behavior` can
   sit on any property. `animate` names any property accepted by `lua::nodes::accepts`;
   `Animatable::from_value` chooses number, `"NN%"`, `#` colour or numeric edge table. Different
   shapes snap; name lists are gone.
2. **Edge tables tween per edge.** `Animatable::Edges([f32; 4])` uses absent edges as `0`, as
   `parse_edge_insets` does, and writes a four-key table per frame. This supplies the reference's
   `x`/`y` slide and drop without a transform.
3. **`from` is the entry.** A spec may carry `from = <value>`; an undisplayed property starts there.
   Absent retains ADR-0145's first-value rule and QML's initial-binding behavior. The reference uses
   three `enabled: root.settled` guards in `PanelHost.qml` because `Behavior` fires on construction.
4. **`delay(signal, ms)` is a pull-based clock.** A read records value/due time, returns the held
   value and arms `DelayDeadline`; a later read adopts it, an earlier reversion cancels. The loop is
   timeout-free when idle (ADR-0124). Round the remaining hold up to a millisecond: truncation
   returned hundreds of microseconds early, about 500 times per close on the first live run.
   `visible = linger(open, ms)` keeps a surface mapped through exit; hidden subtrees retain content
   (ADR-0124). `PanelHost.qml` uses a `Timer` and six `retained*` properties.

Keep away from a `Behavior` that overwrites the real property: downstream bindings would re-evaluate
per frame, while the pass's target remains truth and only the retained node holds display value; no
Lua runs per frame (ADR-0131). Qt animates unmapped windows; frozen subtrees do not tick. One table
per node replaces a six-line per-property `Behavior`.

Not built: removed `list` items have no node left to ease, so dismissal snaps; `scale` and `rotate`
need paint-only transforms; sequences and loops, such as the battery plug flash, need a running-state
model.

## 0147. `geometry(name)` publishes a node's laid-out rect to Lua, written quietly by the pass, because a reveal that slides a card by its own height needs the height

`PanelHost.qml` slides from `y = -height`. Porting that under ADR-0146 used a theme constant sized
to the tallest card, which made a 250 px card travel 760 px in 147 ms, off screen for the first 60
ms of open and gone within two close frames. Lua needed the measured height.

1. `geometry(name)` is a name-keyed signal like `hover`/`scroll`; `:set()` is refused. A node
   declaring `geometry = geometry(name)` is measured; pass/tween tick write absolute
   `{ x, y, width, height }` after solve, in the space `on_click` and `hover_rect` report.
2. A tick writes quietly, so moving a card does not run Lua every frame (ADR-0131). A changed pass
   write earns exactly one follow-up (same-day amendment): a growing section's switched panel
   `height` cannot leave the card one pass behind. One, not two, prevents a self-measurement loop.
   The follow-up re-resolves the instances that read the moved rect; the writer is not a reader.
3. Not a `hover_rect` extension: it is written only while the pointer is on the node and names an
   input region. Measuring must not change hit-testing.

Not built: `width`/`height` bound to an ancestor's geometry signal is a QML-style binding loop; only
the one-pass lag prevents further protection.

Amendment: the follow-up runs in the turn that earned it, before the swap. A swap that asked for a frame
callback held the corrected paint back a refresh (ADR-0304). A turn runs at most four passes, scroll clamps
included; what is left, and what a tick, startup or a reload owes, takes the next turn. Hover that layout
rewrote owes one pass, never two in a row.

## 0148. `obelisk toggle <name> <value>` sets a state or restores its declared initial, so one keybind opens and closes a modal named by a string

The three modals became one `state("modal", "")` holding the name, like `activeModal`, so two cannot
stack. `toggle <name> <value>` stores the value or restores the registry's initial on a match. It is
a `set` with one comparison, the scalar `literal_was_edited` makes, so `obelisk toggle modal launcher`
works for any scalar state. Not built: toggling between two non-initial values; use two bindings or
a boolean.
## 0149. `scale`, `rotate`, `translate` and `origin` are one paint-only affine on every node, because the solver must never see a transform

QML gives every `Item` `scale`, `rotation` and a `transform` list. The reference config uses
`scale` on launcher rows, wallpaper tiles and the modal card. This tree had none, so a hover zoom
had to tween `width`, moving siblings.

1. Every node has four properties shaped like CSS `transform`: `scale` (number or `{ x, y }`),
   `rotate` (degrees), `translate` (`{ x, y }` px) and `origin` (box fractions, centre by
   default). They compose into one matrix about the origin.
2. The transform is paint-only. `LayoutStyle` parses it into `ResolvedNode::transform`; the solver,
   `geometry` and siblings see the untransformed box. `layout::paint` emits the node and subtree
   as one `Draw::Transformed` group and sets the canvas matrix, so text, images and rounded clips
   need no transform knowledge. femtovg's scissor follows the matrix.
3. Hit-testing maps the pointer through each inverse, so a scaled tile is clicked where painted;
   input regions use painted bounds. A zero scale paints nothing and takes nothing.
4. The existing shapes tween them: a number, or `{ x, y }` as a second table-tween key set. An
   absent axis uses the property's default, `1` for `scale`.

Not built: ancestor clips travel with the group, so a scaled child overflowing its parent is cut by
the parent's box scaled with it; nested transforms are not composed into input regions; skew and
3D. Each is a few lines when a consumer appears.

## 0150. A dropped child with an `animate.exit` block stays as a leaving node until its tweens finish, because a node the tree no longer holds has nothing left to ease

`animate` (ADR-0145) eases a property between passes, and `from` (ADR-0146) covers a node's first
pass. A dropped child was destroyed immediately. `util.linger` holds a whole surface whose
`visible` source dropped, not one list row.

1. `animate.exit = { duration, easing, <property> = <target>, ... }` is one spec for every target,
   like QML's `ViewTransition` on `remove`. It runs after the model row is gone and parses on every
   live pass, so a bad block is refused while its node can still identify the error.
2. Reconciliation keeps dropped children after live children as **leaving nodes**, outside the
   solver and holding their laid-out rect. Each pass advances tweens, reparses paint and any pixel
   `width`/`height`, then drops the node when nothing is in flight. `depart` starts each target from
   its displayed value, or its identity if unset (`1` for `opacity` and `scale`, `0` otherwise),
   so `exit = { opacity = 0 }` fades from opaque.
3. They are painted and nothing more. `in_flow()`, used by flow measurement, hit-testing, input
   regions, `geometry` writes and autofocus, is `visible && !leaving`. A leaver cannot swallow a
   click intended for the card that moved into its gap. `contains_node` treats it as a child for
   painting, but not as a live tree node, so a held draft from ADR-0108 cannot keep keyboard focus
   or run `on_submit` for a removed card.
4. A leaving node is never paired again. A re-added `id` is a new node beside the fading one, as
   with a fresh QML delegate. A hidden child or child without an exit block disappears immediately.

Not built: `visible = false` runs no exit (`util.linger` is the surface-level answer, and a hidden
node's subtree is frozen); an exit below a dropped parent does not run, because reconciliation
only asks the dropped child to depart, so declare it on the node the tree actually drops; siblings
snap into the gap rather than easing, which would be a second move-transition mechanism; and a
leaver does not reflow. Only painted properties move
it, so `translate` slides it out while `margin` eases a number nothing draws, `width` resizes the
clipped subtree, and changing `text` keeps the string it was fitted to while colour and other
paint continue moving. An absolute-positioned solver pass is the upgrade for reflow.

Amendment: a content-sized axis of the parent grows to span its leavers' last rects
(`solver::hold_leavers`). Decision 3 left a lone leaver's parent, and a content-sized surface
around it, at `0x0`, clipping the whole exit. Siblings still close up at once; the parent lets go
on the frame the last leaver drops.

## 0151. The easing set is QML's whole `Easing.Type` list plus CSS's cubic Bezier and steps, because eight curves is a menu and the ninth request is always the one missing

`animate` shipped with eight easings (ADR-0145), matching the reference config. A fixed menu leaves
no answer for motion that needs different weight.

1. Provide all thirty-one QML names without the prefix, so `easing.type: Easing.OutBounce` ports by
   dropping four characters: `Quad`, `Cubic`, `Quart`, `Quint`, `Sine`, `Expo`, `Circ`, `Back`,
   `Elastic` and `Bounce`, each with `In`, `Out` and `InOut`, plus `Linear`. `InOutQuad` remains
   default. The full list is the port surface; a partial list turns a moved `NumberAnimation` into
   a runtime error. Fifteen are a name, table row and one-line arm, covered by one reflection test.
2. Write most `In` arms once; reflect them for `Out` and use two halves for `InOut`. `Back` and
   `Elastic` are written out because Penner changes `Back` to `s * 1.525` and `Elastic` to a period
   of `0.3 * 1.5` for `InOut`; reflecting `In` gives a different curve. The test compares all
   thirty-one at one quarter, one half and three quarters with Qt's `QEasingCurve`, not this
   module's other arms, avoiding a reflection tautology that let both exceptions be wrong.
3. A table adds CSS's two unnamed curves: four numbers mean `cubic-bezier(x1, y1, x2, y2)`, solved
   for `y` at the parameter whose `x` is progress. `{ steps = n }` means `steps(n, jump-end)`.
   Both are one `easing` value.
4. Only Bezier control `x` values are bounded to `[0, 1]`, because otherwise the curve doubles
   back and one progress has multiple answers. `y` values are free, allowing `OutBack`-style
   overshoot.

`dev-config` is unchanged: it uses seven of the original eight and `OutBack` once, all already
available. This is framework generality, with tests as its only consumer until a config asks for it.

Not built: parameters for named `Elastic` period or `Back` overshoot, as QML's
`easing.amplitude`/`easing.overshoot` provide. A Bezier covers smooth cases; a spring uses velocity
rather than a progress curve and is a separate mechanism.

## 0152. `keyframes` walks a property through a list of values and `loops` repeats the walk, gated by nothing but whether the entry is there, because a shell has no way to call `restart()`

Five reference animations are a `SequentialAnimation` or looped `NumberAnimation`: two spinners,
the power menu's breathing countdown, the battery's plug flash and the lock screen's shake.
`animate` (ADR-0145) could only ease one property from its current value to one resolved target.

1. `keyframes` is a list of at least two values. The first is the start; each later value is a
   segment eased over the entry's `duration` and `easing`, or its own `{ value, duration, easing }`.
   A zero-duration segment jumps like QML's `PropertyAction`; equal values hold like
   `PauseAnimation`.
2. `loops` is a count or `"Infinite"`; absent means one.
3. A sequence owns its property and reads neither the pass-resolved value nor a target, as
   `SequentialAnimation on <property>` does.
4. There is no `running` flag. `animate` is already bindable, and entry presence gates it, so
   `animate = counting:map(function(on) return on and { ... } or {} end)` starts and stops it.
   Without an entry, the property falls back to the pass value, mirroring the reference's
   `onRunningChanged: opacity = 1.0`.
5. Phase uses whole nanoseconds against the frame list, not elapsed seconds in an `f32`. An
   endless sequence runs for the process lifetime; a 24-bit mantissa loses millisecond resolution
   after two hours and a whole 100 ms cycle after a fortnight, making a spinner freeze and jump.
6. The run is stateless in its value and stateful only in `Tween::resting`. Frame selection derives
   from elapsed time, so reconciliation carries nothing; a completed counted sequence remains at
   its last frame, while `resting` distinguishes it from a never-started entry. Without that bit,
   completion would drop the tween and the next pass would restart it.

Not built: a trigger. Two sequences run forever; the battery plug flash, click flash
(`clickFlash.restart()`) and lock-screen shake (on failed unlock) are imperative `restart()` calls,
but this engine has no imperative node call. A one-shot runs once per entry; refiring removes and
re-adds it across two passes. A pulsing signal belongs with `delay`, not here. Also not built:
easing between whole sequences or a sequence on a property already driven by another sequence.

## 0153. `pulse(signal, ms)` is the trigger and `delay` is a spec's lead-in, because the three animations left in the reference config are fired by a call this engine will never have

ADR-0152 defines a one-shot but no way to fire it twice. The battery plug flash, click flash and
lock-screen shake are `restart()` calls from signal handlers; the other two reference sequences run
forever. A declarative config has no call site, so it needs a signal meaning "a change just happened."

1. **`pulse(signal, ms)` is `delay(signal, ms)` read from the other side.** `delay` returns the old
   value until a change settles for `ms`; `pulse` returns `true` for `ms` after a change. Both are
   pull-based, compare against remembered state and arm one poll-loop timeout, renamed from
   `delay` to `WakeDeadline`, `next_wake_deadline` and `take_due_wake`. A change inside an open
   window restarts it rather than extending it, like `restart()` on a running `SequentialAnimation`.
2. **A pulse gates an entry; it does not start an animation.**
   `animate = pulse(clicks, ms):map(function(on) return on and { opacity = { ... } } or {} end)`
   adds a sequence while open and removes it after. ADR-0152 decision 4 already makes entry
   presence the gate; `pulse` only causes the two passes.
3. **The window belongs to config.** A short pulse cuts its sequence off; the engine does not size
   the window from the animation, since pulses gate non-animations too. The whole window accepts
   `[1, 60000]` ms, the `delay` bound. A value rounding to zero is refused.
4. **A pulse fires on any change, and one edge is a `computed` away.** The reference's
   `onIsPluggedInChanged: if (isPluggedIn)` becomes
   `computed({ pulse(plugged, ms), plugged }, function(fired, on) return fired and on end)`.
   `edge = "rising"` would duplicate that composition.
5. **`delay` on a spec is the lead-in a sequence lacks.** An equal-value segment pauses between
   frames (ADR-0152 decision 1), but a sequence cannot pause before frame one. `delay = ms` holds
   the property, then runs, like CSS `transition-delay` and the wrapper QML's `PauseAnimation`
   needs. It is one saturating subtraction in `Tween::progressed`; `at` and `done` both include it.
   A sequence offsets the whole run once, loops included, from when its first frame is left.
6. **A delayed tween still asks for frames while waiting.** It repaints its unchanged value up to
   sixty times a second. Avoiding that would make the frame loop distinguish waiting tweens; the
   one flag already ticks the whole scene (ADR-0145), so the delay costs no extra mechanism.

`dev-config` gains the plug flash: `pulse` on charging state, gated to the rising edge by
`computed`, driving `loops = 2` of `PropertyAction`/`PauseAnimation` pairs represented by
zero-duration and equal-value segments. The click flash and shake use the same shape over a
handler-written `state` counter and remain for future ports.

`delay` has no consumer in `dev-config` or the reference. This is not ADR-0151 restated: that ADR
completes QML's 31-name list already reached by the reference; this supplies the lead-in ADR-0152
made unwritable before frame one.

Not built: predicate pulses (`computed` composes them), zero-width pulses for a dirty pass, or
per-keyframe `delay`. Frame `duration` already handles the last, and a zero-value segment before
the list provides a hand-written per-sequence lead-in.

## 0154. A `spring` is a third kind of motion, not a thirty-second easing, because the one thing an easing cannot do is keep its speed when the target moves

The reference has no `SpringAnimation` or `SmoothedAnimation`, and the roadmap requires a real
consumer before adding one. The need is behavioural: `animate` retargeting starts a fresh curve
from a standstill at the displayed value (ADR-0145's `retarget`). Hover, drag or measured geometry
therefore visibly stops and restarts. A spring carries velocity instead of position on a curve.

1. **Use displacement units.** `s` is the fraction left to cross, `1` at start and `0` at target;
   the value is `to + s * (from - to)`. One scalar works for numbers, percentages, colours and edge
   tables through existing `lerp(from, to, t)` with `t = 1 - s`. Overshoot is `t > 1` and the
   property's range clamps it as `OutBack` does. The rest threshold is dimensionless and set to
   `1e-3`, a thousandth of the displacement; property units would need an epsilon that
   distinguishes pixels, opacity and 8-bit colour channels.
2. **Solve in closed form.** `Tween::at` remains a pure elapsed-time function, as both passes and
   ticks call it and ADR-0152 forbids running value state across reconciliation. Per-frame velocity
   integration would drift with refresh rate and put outputs at different rates out of step. The
   underdamped, critically damped and overdamped cases solve
   `s'' + damping * s' + stiffness * s = 0`; the sign of `stiffness - (damping/2)^2` is compared
   with a threshold relative to `stiffness`, not a fixed threshold, so soft and stiff springs are
   classified consistently.
3. **Require `stiffness` and `damping`; omit `mass`.** Mass divides out and would only rescale the
   other two. There are no defaults: implicit spring constants cannot be read or tuned. These are
   not QML's `spring`/`damping` scalars because the reference never uses the type.
4. **A spring has no `duration`; only it may omit one.** `duration`, `easing`, `loops` and
   `keyframes` beside a spring are refused, as ADR-0152 refuses `from` beside a sequence. A
   `loops` without `keyframes` is refused too. Two timing descriptions are a config bug, not a
   precedence rule. Amended by ADR-0329: a spring beside `keyframes` springs each segment.
5. **Live fields are a type.** `AnimationSpec` becomes a `Motion` enum: `Eased { duration,
   easing }`, `Sequence`, `Spring`. The old doc comments said when `duration`, `easing` and
   `sequence` were dead; this third motion made that a three-way puzzle, resolving ADR-0152's
   deferred review request. `delay` stays on the spec because it applies to all three.
6. **`done` uses an envelope bound.** Each regime bounds its solution by
   `amplitude * exp(-rate * t)` and inverts it, computing settle time at parse time. The bound is
   late, never early: late only leaves the property on its target for an extra frame. It is capped
   at sixty seconds so near-zero damping cannot request frames forever. `at` pins exactly `1` after
   settle so the property reaches the pass-resolved value.
7. **Retarget hand-over is a projection.** Both runs use `value = to + s * (from - to)`. Matching
   value rate projects the old rate onto the new displacement, exact for one number and the closest
   scalar for colours or edge tables whose components differ. A target nearly equal to the current
   value can make the projection enormous, so it is bounded.
8. **An unchanged pass carries only the spring.** `velocity` is the rate handed over at retarget,
   never config data, so re-parsing otherwise yields rest. When the two constants match, the running
   spring survives; `delay` is reread and editing it lands on the moving spring, while editing a
   constant creates a parsed-rest spring. Neither restarts a run whose target did not move.

`dev-config` does not use this; tests are its consumer, as with `delay` under ADR-0153. The roadmap
gate remains unchanged: decide against a real consumer before adding a spring. The trade is roughly
two hundred lines for three second-order regimes, with the hand-over ceiling recorded on
`Spring::handed` and no config to catch a regression; a gate edited by the change it gates is not a
gate.

Not built: `mass`; springs on individual sequence segments; per-channel colour velocity (the ceiling
is `Spring::handed`); or `SmoothedAnimation`, which limits velocity and would be a fourth motion.

Amendment: the spring stays. The owner kept it, so removing it is no longer an intent, only a note
that the code is separable. The roadmap gate still governs the next addition to that row.

## 0155. The engine's test suite guards no `dev-config` component, because nineteen files nothing ships are sample usage and not product

Six tests in `renderer/src/lua/mod.rs` loaded `dev-config/obelisk` to test what
`components/panel_card.lua`, `panel_header.lua`, `toggle.lua` and `panel_toggle_card.lua` build and
how `on_click` filters a button. ADR-0154 moved four engine tests off that load; these remained
because replacing them seemed to require a Lua runner.

1. **`share/starter` ships one file, `shell.lua`.** The nineteen files under
   `dev-config/obelisk/components/` are not installed, referenced by the starter, or delivered to
   engine users. They are one config's implementation, so tests that fail on a sample restyle test
   the sample.
2. **The six engine contracts are already fixtures.** The non-pure-Lua contract is `on_click`'s
   second argument, covered in `wayland/input.rs` by
   `on_click_takes_the_button_name_as_a_second_argument_beside_the_rect`,
   `on_clicks_argument_is_the_buttons_rect_as_four_named_fields`, and the `BTN_RIGHT`/`BTN_MIDDLE`
   mapping. The six tests called handlers directly from Rust and only tested each component's
   `if button == "left"`.
3. **Delete, do not move.** These components need `panel`, `text`, `state` and node builders from
   the engine VM, so a Lua spec runner would require a new engine subcommand beside `obelisk check`
   for a sample-only consumer. `just check` already parses every Lua file and type-checks
   `dev-config` against `lua-meta`; runtime behaviour belongs to running the sample shell.
4. **Keep `require_resolves_the_nested_modules_the_shipped_dev_config_actually_splits_out`.** It
   tests the shipped tree's `?` substitution across dotted `config.theme` directories, which a flat
   fixture cannot test. That is the config-shape case ADR-0154's sweep retained.

This gives up a guard on four components exercised by a live shell. If one moves into `share/starter`,
it becomes product and decision 3's runner is justified. Until then, engine tests test the engine.

Amendment, ADR-0208: decision 4 is withdrawn; no engine test loads `dev-config`.

## 0156. A swap handshake hands back every frame it is not the reader of, because the Candidate asks for its capabilities before it signals ready

On 2026-09-07 a live session locked with no PAM worker behind the lock screen. It rendered and took
keystrokes but could not authenticate under `ext-session-lock-v1`, a lockout rather than a failed
unlock; recovery used ADR-0060's takeover marker.

The Renderer evaluates `shell.lua` before `ReadySignal` (`wayland/mod.rs`: evaluate, bind,
clear, signal). ADR-0070 decision 1 makes reading `obelisk.<capability>` queue a `StartCapability`,
so Candidate starts precede the signal awaited by the swap. `SocketCandidateLink::recv_matching`
logged and threw away everything that was not the frame it wanted, on every swap, not only a rushed
one. Idempotent `Capabilities::start` hid it because the prior generation usually had the same
names; the first read at boot is `lock`.

1. **Defer non-handshake frames.** `recv_matching` keeps them in arrival order for the caller. The
   shared bug affected `StartCapability`, `Command`, `SetState`, `LockReport`, `RequestReload` and
   `ReevaluateReport`; `main.rs`'s stale-`LockReport` comment states the cost.
2. **Still drop `ReadySignal` and `PresentationEvidence`.** This link is their only reader, so an
   out-of-order one is stale or a wire desync, not work owed to another handler.
3. **Replay through the main-loop `match`, from a queue before the socket.** Re-queueing onto the
   inbound channel is unsafe: `MAX_INBOUND_FRAMES` bounds it for flood control, and replay would
   await a path not being drained or `try_send` and drop under load. A `VecDeque` in `next_inbound`
   preserves order, needs no second handler, and its synchronous pop is cancel-safe.
4. **Replay whether the swap succeeded or failed.** The handshake consumes the frames before its
   result is known, and its Candidate may still become authoritative.

Not built: acknowledgement for `StartCapability`. A connection dying mid-write still loses one, and
the Renderer-side `started` set asks once per generation. That narrower hole needs a second occurrence
before it grows a protocol.

Measured live on 2026-09-07 on the same machine and swap, with one surface added to `dev-config`,
by A/B'ing the binaries: **26 frames dropped before, 0 after**. Twenty-one were `StartCapability`
(every config capability, including `lock`); five were `Command` envelopes carrying
`storage.open` for the state file, `files.watch` for the wallpaper directory, `sysinfo.configure`,
`idle.register` and `updates.configure` with the whole package list. Thus every topology reload lost
capabilities, hidden by inherited controllers. The roadmap called the drop silent, but
`recv_matching` logged each frame and both generations; the missing step was reading the log.

Amendment (2026-09-15): the "Not built" hole does not exist. A `StartCapability` that fails to leave
closes the connection, and the Renderer exits (ADR-0059); the listener's other drop points close it too
or replay the frame. `start(lock)` is a no-op, since the lock controller is built at boot. The one drop
on a live connection is a decode failure from a mismatched Renderer binary, which breaks every frame,
not starts alone. No acknowledgement is owed.

## 0157. The layout pass owns the evaluation memo, because a config's shared computed was answering once per property rather than once per pass

ADR-0044 decision 3 only memoized within one `EvaluationMemo`; `node::resolve_properties` called
`Signal::get_value` once per property, so a computed reached by twelve properties across four nodes
ran twelve times per pass. `signal.rs` deferred widening it for a real measurement.

Every live `dev-config` signal getter was timed with `CLOCK_THREAD_CPUTIME_ID` under 40 spinners on
20 cores, the contention a `cargo build` produces:

| | worst getter CPU | getters over 500us in ~20s |
| :--- | ---: | ---: |
| Per-property memo | 1.35 ms | 87 |
| Per-pass memo | 0.57 ms | ~3 |

Against the 5ms cap, headroom changes from 3.7x to 8.8x. `row.padding` in
`components/expanding_pill.lua`, a four-link `linger`/`delay`/`hover` chain, exceeded 5ms once during
boot under a parallel build, so the scene kept its prior frame; the chain did no real work and
measured 1.20ms cold, second worst.

1. **`LayoutPassBudget::enter` opens the memo and `Drop` closes it.** The existing RAII holder's
   `owner` flag makes `EvaluationMemo::enter` inside a pass non-owning, so the table outlives it.
   The pass takes it unconditionally: no `Computed` runs at pass start, and both budget fields
   assume
   one live holder. The change is four lines, two setting and removing the table. Nesting would let
   the inner `Drop` clear the outer deadline; a flag on one field would falsely imply nesting
   safety.
2. **Outside a pass nothing changes.** Startup evaluation and `notify_change` still let the outermost
   `Computed` own the table, preserving a handler that `:set()`s between its own `:get()`s.
3. **Two mid-pass writers now land a pass later for every reader.** `layout::scene` writes a
   `Scroll` cell for the clamp and publishes a `geometry(name)` rect while walking the tree. All
   readers now see the pass-start value, rather than pre-write above and post-write below the
   writer.
   That makes `LiveSignalHandle::set_quiet`'s next-pass contract true; `Scene::settle_geometry`
   already
   schedules the follow-up pass.

Not built: caching across passes. No code here observes a `state` or `Live` cell changing between
passes, so `Watcher` still decides staleness; an invalidation graph is a separate design.

## 0158. The Renderer says when it forgot its idle thresholds, because the Supervisor was clearing them after the replacements arrived

`Loader::evaluate_named` drops local threshold callbacks before evaluation, then the config
re-registers them. The Supervisor separately cleared its fan-out from `answer_unchanged_report`; the
order deleted the new registrations.

1. Supervisor sends `Reevaluate(sequence)`.
2. Renderer forgets callbacks, evaluates, and `register_threshold` sends an `idle`/`register`.
3. Renderer replies `ReevaluateReport::Unchanged`.
4. Supervisor calls `reset_registrations`, deleting that registration.

After an in-place reload no config threshold could fire. `cleanup_generation_thresholds` emptied the
fan-out, so `spawn_idle_event_forwarder` expanded each `idled`/`resumed` to no events. Live config
callbacks confirmed zero `on_idle` and `on_resume` calls across 22 minutes without an inhibitor.
`modules/global/idle.lua` clears `idle.since` and its armed stamp in `on_resume`; a lost resume makes
a five-minute lock count from the first idle despite input. `power-off-monitors` changes `wl_output`,
the Renderer sends `RequestReload`, and the reload breaks the next cycle.

1. **`IdleRegistry::forget_thresholds` sends `idle`/`forget_thresholds`.** Clearing and sending are
   one ordered act on the generation's socket, so new registrations follow it. It is silent with no
   registrations, so a config without thresholds does not start `idle` through reload.

   `replay_pending_registrations` takes queued registrations into a local vector before installing
   them. A forget in that window clears the queue and fan-out, then replay reinstalls what it took;
   this is reachable only before notify goes live.
2. **Both threshold arms of `dispatch` run inline.** Spawning each would let forget and register
   apply in either order. Neither awaits: fan-out uses `std::sync::Mutex` and Wayland calls are
   synchronous. `Inert`/`Live` becomes `std::sync::RwLock` and both methods are `fn`; inhibit stays
   async and spawned because it makes a D-Bus call.
3. **`answer_unchanged_report` resets nothing.** It also zeroed generation inhibit counts and closed
   the logind fd while the live VM retained its hold record. The shell dropped a `microphone`
   inhibitor on the first reload, then believed it still held one and never reacquired it. An
   in-place reload keeps the generation; only thresholds were forgotten.
4. **Move `reset_registrations` to reap.** Once decision 3 landed it had no other caller, and swap
   never called it. A superseded generation kept its fan-out for the Supervisor's lifetime, logging
   pushes to a dead connection after every idle transition. This was the roadmap row *Idle
   registrations outlive their generation*.
5. **Exclude `forget_thresholds` from generated `invoke`.** It is an `IdleAction` on the socket but
   a config call would unregister its own thresholds. `idle` now pairs with no action schema in
   `stubs::capability_schemas`, so `IdleCapability` has no `invoke` at all.

A doc comment on the new variant would cause a third bug: schemars emits a flat `enum` for a plain
unit enum and `oneOf` once any variant is described, while the stub generator then read only the flat
form. One `///` emptied `IdleCapability`'s `invoke` union without failing anything but the golden
test.

Not built: registration acknowledgement. A lost `register` remains lost, the roadmap's *Capability
start acknowledgement* row for a different frame.

Amendment, ADR-0444: `forget_thresholds` goes out when the reload applies, still ahead of the new registrations.

## 0159. Re-arming the idle listeners on release was tried and reverted, on evidence that turned out to be something else

`IdleGate::observe` returns before recording, so a seat that idles during a logind block is absent from
the `idled` set. `set_blocked(false)` has nothing to replay and no later event to expect, because a
notification that has sent `idled` never sends it twice. The hole is real; ADR-0139 decision 4 calls
it "still wrong, but safe".

`notify::rearm_listeners` tried to destroy each live `ext_idle_notification_v1` on release and create
a fresh one. It was reverted the same hour.

1. **The triggering symptom was not this hole.** A countdown failing after a dropped logind hold was
   read as the replay gap. ADR-0160 measured a browser's Wayland surface idle inhibitor during the
   same event: the compositor withheld `idled` from every gated listener, with or without a block.
2. **The revert symptom was not rearming.** Idle went silent after running and needed a restart, but
   three Supervisors shared one config directory and truncated the same log; the Wayland inhibitor
   remained up throughout.
3. **The revert stays.** It is not known bad, but nothing measured it. A release one log line before
   the lock stage fired two lines later looked like compositor resolution against last input rather
   than creation time. Log lines have no timestamps, and the stage deadline could have arrived
   anyway. The question is open.
4. **The hole goes to the roadmap** as a code-level gap with no demonstrated live cost; every symptom
   attributed to it has another explanation.

The method lesson is to instrument the layer that distinguishes "not being told" from "told and
dropped": the Wayland event handler, first and last layer reached. Three diagnoses were previously
treated as settled from correlation after changes whose symptoms moved independently.

## 0160. `obelisk.idle` reports that the compositor is withholding idle notifications, because nothing else can see a surface inhibitor

ADR-0141 put foreign logind inhibitors in `IdleState`, but `zwp_idle_inhibitor_v1` is surface-scoped.
A browser can hold it during a video call, and the compositor then withholds `idled` from every
`get_idle_notification` listener. `BlockInhibited` does not report it, so `inhibited` was false and
the countdown sat at zero without an explanation.

During a Google Meet call in Zen, zero `idled` events reached the Supervisor's Wayland handler over
four minutes of an untouched seat, with the logind gate open and threshold registered.

Quickshell exposes both protocol choices through `IdleMonitor::respectInhibitors`;
`idle_notify/proto.cpp` selects `get_idle_notification` or `get_input_idle_notification`. This
derives one answer from both.

1. **Bind `ext_idle_notifier_v1` at `1..=2` and pair every listener.** Version 2 adds
   `get_input_idle_notification`, which the compositor may not withhold. A duration has two
   `ListenerId`-distinguished listeners. Input events never reach config; the twin makes silence on
   the gated listener evidence rather than evidence of a busy seat.
2. **Report "the compositor is withholding notifications", not "an application holds a surface
   inhibitor".** The observation does not prove the cause: niri folds freedesktop screensaver
   inhibition into the same flag, sway adds focus and fullscreen policy, and the protocol lets an
   ordinary notification weigh inputs the twin does not. The holder has empty `who` because no
   protocol names one, and `why` states the observation.
3. **Only the shortest fired threshold votes.** Any-of is wrong: releasing an inhibitor restarts
   gated timers, so 1s and 300s listeners fire a second and five minutes later; any-of would call
   that five-minute gap a held inhibitor. The first implementation shipped with a test asserting
   any-of.
4. **`Resumed` clears both halves of its pair.** Clearing only the reporting half makes the answer
   depend on read order: a gated `Resumed` alone leaves the input half idle, which reads as a
   holder,
   and the input `Resumed` behind it is no evidence and preserves the false positive. Every wake
   could then latch a false holder while the seat stayed busy.
5. **No evidence is not evidence of nothing held.** Divergence exists only while idle, so
   `wayland_inhibited` returns `Option<bool>` and `PublishedIdle` keeps its last value through an
   active seat. The value has no staleness bound and can persist through continuous use.
6. **`PublishedIdle` merges both sources and holds its lock across send.** Logind and compositor
   watchers run in different tasks; releasing between settle and send let the other writer overtake,
   leaving an older payload last with `last_sent` already past it.
7. **A version 1 compositor falls back to logind-only** rather than failing to bind.
8. **A generation appears once per duration in the fan-out.** The list is destinations, and the
   Renderer already runs each callback held at a duration for every event. Two
   `register_threshold(300, ...)` entries therefore ran every callback twice, or four times; each
   half had passed alone, but the pair was wrong.

Draining the raw channel before answering narrows the window where one pair half is read alone, but
does not eliminate ordering artifacts in the published answer.

Not built: naming the holder or checking while the seat is in use, because no protocol provides
either. A dedicated zero-timeout detector could answer live, and `timeout: 0` is valid, but it is
deferred: always-idle behaviour is compositor-specific (Hyprland matches it; Smithay reinserts a
timer) and wakeup cost was not measured.
## 0161. The PAM worker is reached through `/proc/self/exe`, because reading that link strands a locked session

`spawn_worker_and_exchange` re-execs this binary to run PAM off tokio (ADR-0028). `current_exe()`
*reads* the magic link into a pathname. After the binary is replaced, the kernel appends " (deleted)"
and the path no longer exists, so the spawn fails with `ENOENT`. The lock screen reports "could not
start authentication" and cannot unlock the session. This occurred twice on 2026-09-07, including
with the session locked and the user on a TTY:

```
/proc/3342256/exe -> /mnt/Work/0Coding/1Rust/obelisk-shell/target/debug/obelisk (deleted)
```

A `cargo build` triggers it here. `pacman -Syu` does the same to an installed `obelisk` during a
locked session, which is the ordinary upgrade path rather than an exotic deployment.

1. **Execute the link, do not read it.** `SELF_EXE` is the literal `/proc/self/exe`. The kernel
   follows it to the inode already pinned by this process, including after unlinking, so the worker
   starts from the same code as the running Supervisor. One line.
2. **`renderer_binary_path` is not affected and is unchanged.** `with_file_name` replaces the whole " (deleted)"
   filename with `obelisk-renderer` and produces a real sibling path.
3. **Rejected: an `O_PATH` fd pinned at startup, exec'd with `execveat`.** It works and is needed
   only if procfs becomes unreachable; for an ordinary upgrade it adds machinery at the exec
   boundary
   for the same survival.
4. **Rejected: a long-lived worker started at boot.** It adds supervision, restart, and per-request
   state, while a crash reintroduces the exec problem. A transaction per attempt is correct.
5. **Rejected: caching or re-resolving an install path.** It selects new worker code for an old
   Supervisor's protocol, fails during the replacement gap, and creates a TOCTOU: a writable install
   directory could make replacement code receive the password.

Pinning the executable does not pin the PAM stack. A fresh exec loads shared libraries through the
ELF interpreter, so libpam and its modules come from the current installation. The old Supervisor
holds the unlock decision, so replacing its file does not patch it. Security fixes apply at a
controlled restart after unlocking; this only guarantees a way to unlock.

The failure path is fixed too, because a worker can fail to start for other reasons. `apply` already
held the lock and cleared `authenticating`, allowing a retry, but counted every failure as an attempt.
It now counts only `AuthFailed` and `MaxTries`. Otherwise a config limit based on `attempts` could
lock the user out for an unanswerable failure. `StartFailed` names the repair rather than only the
error, and `dev-config`'s lock status now wraps; at 380px it had clipped to
"could not start authentication: pam worker f".

Not fixed: removing the loader or a library required by the old executable still stops the worker;
no exec strategy survives that.

## 0162. The network panel's missing facts are capability gaps, not config workarounds

`NetworkPanel.qml` draws six facts that `obelisk.network` cannot answer. Config fakes two and drops
four. This list lets us remove the fakes when the capability grows instead of hardening them into
config idiom. `NetworkState` carries `available_networks`, `connect_error`, `connected`, `connecting_ssid`,
`ethernet_enabled`, `networking_enabled`, `password_ssid`, `scanning`, `ssid`, `strength` and
`wifi_enabled`; `AccessPointInfo` carries `active`, `band`, `secure`, `ssid` and `strength`; `invoke`
accepts `set_networking_enabled`, `set_wifi_enabled`, `set_ethernet_enabled`, `scan`, `connect`,
`cancel_connect` and `forget`.

1. **`AccessPointInfo.saved`.** The mirror shows forget only for a known network (`network.known`).
   Without it every row offers to forget a network with no NetworkManager profile, a no-op the user
   cannot predict.
2. **A `disconnect` command.** The mirror separates leaving a network from deleting its profile.
   Config offers only `forget`, so dropping a link also destroys credentials.
3. **`NetworkState.link_type`.** The mirror reads `linkType`; config infers wired from the
   `ssid == "Ethernet"` sentinel. That display string is not a type and fails for a real SSID of
   that
   name.
4. **`NetworkState.ip_address`.** The mirror's wi-fi tile shows the address. Config repeats strength,
   which the adjacent glyph already conveys.
5. **Ethernet `speed`.** The mirror shows the negotiated rate; config shows no detail.
6. **`ethernet_interface` and a `ready` flag.** The mirror disables the wired tile without an
   interface and says "Unavailable". Config cannot distinguish absent hardware from a disabled radio
   and says "off" for both.

1 and 2 come first: together they are the difference between a panel that manages saved networks and
one that only joins them. 4, 5 and 6 are readouts; 3 removes a workaround rather than adding a
feature.

Rejected: deriving these fields in config from what already arrives. `saved` is not implied by
`active` or `strength`, and the wired sentinel is the existing attempt at deriving 3. It is the bug,
not a pattern to extend. NetworkManager already holds every fact
(ADR-0037's reasoning for `password_ssid`: what NetworkManager knows does not belong in config).

Rejected: one `network_details` blob. Each field has an independent consumer, and panel drift is
separately visible, so the fields can land one at a time.

## 0163. `PolkitState` cannot describe polkitd's prompt, so the dialog hardcodes it

`PolkitDialog.qml` draws three properties of the authentication request that `obelisk.polkit` cannot
answer. `PolkitState` carries `action_id`, `active`, `authenticating`, `error`, `icon_name` and
`message`; `invoke` accepts `cancel`, and authenticating is a `secure_submit` target.

1. **`input_prompt`.** The mirror draws polkitd's own prompt and hides the line when it is empty
   (`inputPrompt`, `visible: text !== ""`). Config prints fixed "Password:", which is what pam_unix
   asks for but mislabels a fingerprint or one-time-code prompt.
2. **`response_visible`.** polkitd says whether the answer should echo. The mirror switches
   `echoMode`; config always masks it, so a prompt whose answer is not secret is still typed blind.
3. **Whether the field holds text.** The mirror disables Authenticate until the field is non-empty
   (`passwordField.text.length > 0`). `textfield` keeps content in a native buffer no callback can
   read (ADR-0092's reason the mask stays server-side), so the button is always live and an empty
   submit costs a PAM round trip.

1 is first: the string already exists at the agent boundary, and without it the dialog only serves
password authentication. 2 arrives in the same message. 3 is a `textfield` question, not a payload;
if needed, an `empty` boolean signal is the smallest option that does not expose the text.

Rejected: reusing `message` as the prompt. It is the explanatory sentence drawn above the field;
polkitd sends both, and collapsing them loses the field's label.

## 0164. `PlayerState` describes the track but not what the player will accept

`MediaPanel.qml` greys each transport control from a capability flag and offers a stop button.
`obelisk.mpris` answers neither, so `modules/bar/panels/media_panel.lua` draws every control live and
omits stop. Record these capabilities rather than faking them from `play_state`; they are facts only
the player knows.

`PlayerState` carries `album_art_path`, `artist`, `desktop_entry`, `id`, `identity`, `length`,
`play_state`, `position`, `position_updated_at`, `title` and `url`; `invoke` accepts
`control(id, command)` for `play`, `pause`, `play_pause`, `next` and `previous`, plus `seek` and
`seek_relative`.

1. **`can_go_next`, `can_go_previous`, `can_seek`, `can_control`.** MPRIS publishes all four and
   the mirror disables matching controls. Without them a radio stream shows a useless next button;
   `can_seek` is worse because dragging the seek bar is silently discarded.
2. **`stop`.** `controller.rs`'s `VALID_COMMANDS` has five entries and excludes stop, although its
   test uses `"stop"` as the invalid case. MPRIS `Stop` releases the track instead of holding its
   position as `Pause` does.
3. **`album`.** The mirror's second line falls back title -> artist -> album -> identity. Without
   album, a classical track whose artist tag is empty falls straight to the player's name.
4. **A monotonic clock, or a pushed position while playing.** `position` is valid only at
   `position_updated_at`, which is `CLOCK_MONOTONIC`, but no Lua global reads that clock. The panel
   anchors each push with `os.time()` in an `on_change` handler and adds elapsed seconds; a clock
   adjustment skews the bar until the next push. A monotonic reading beside `obelisk.system.time`, or
   a cadence while `Playing`, removes the workaround. The clock is smaller and can time other
   durations.

1 comes first: four booleans already exist on the bus, and without them three of six controls are
decorative on some players. 4 follows because it is a general capability, not an mpris one.

Rejected: inferring 1 from `play_state`. Seekability is independent of playback; a paused local file
seeks while a playing stream does not.

Rejected: computing elapsed time from `os.clock()`. It returns CPU seconds for this process and stops
advancing whenever the shell is idle, precisely when a track is playing and nothing is being drawn.

## 0165. `Position` is read twice around a state change, and never fabricated

Two changes to `capabilities/mpris/player.rs` follow watching a browser drive the media panel.

**A failed read keeps the last reading, with its timestamp.** `resync` used
`player.position().await.unwrap_or(0)`, turning "the player did not answer" into "the track is at the
start", contrary to ADR-0036 and unlike the adjacent `PlaybackStatus` and `Metadata` arms, which retain their values. The
timestamp now travels with the value; a fresh timestamp on stale data makes extrapolating clients
draw a backwards jump. `-1` means nothing has ever been read, matching `length`.

**A `PlaybackStatus` change schedules a second read 100ms later.** Some players publish `Position`
after the new state, so the signal-time read catches a transition value, sometimes zero for Firefox.
Quickshell uses the same remedy in `MprisPlayer::onPlaybackStatusUpdated`: request the property, then
request it again on a 100ms `singleShot` commented for YouTube. One delayed re-read in the forwarder's
`select!` avoids polling.

Rejected: polling `Position` while playing. It adds a D-Bus round trip per tick for values clients
can extrapolate; ADR-0036 says the value and timestamp pair is enough. Recheck on a transition, not a
cadence.

Rejected: filtering zero in config. `dev-config` did carry that workaround while this was being
diagnosed, and it needed a track identity to distinguish a bogus zero from a legitimate start,
reconstructing in Lua what the Supervisor knows. Handle the player response where it is read.

## 0166. What the player says about its own position is not evidence

Extends ADR-0165, which was written before the player was measured. Driving Firefox over D-Bus:
seek to 340s, then read `Position` back as 340s, `0`, `0`, and finally the true 363s, with
`PlaybackStatus` `Playing` throughout. `Rate` reads `0`; some tracks publish no
`mpris:length`. The zero is transient and can recover after seconds, beyond ADR-0165's 100ms wait.

**Discard a zero `Position` on a track we were already inside** (`resolve_position`). It is a stale
player value that restarts the progress bar. Publish zero for a new track, where it is valid.

**A failed read retains the previous reading only for the same track.** ADR-0165 retained it
unconditionally, so a 30-second track could inherit the previous track's 5:40 and draw past its end.

**`seek_relative` sends the offset to the player** (MPRIS `Seek`) instead of reading a position and
converting to `SetPosition`. That read is the one path `resolve_position` does not cover, so "forward
five seconds" from 5:40 became
`SetPosition(5s)`. When an absolute target still needs conversion and no usable trackid exists, an
unavailable position refuses the command instead of becoming zero, and subtraction is checked.

**The 100ms recheck is disarmed only by its own timer.** Clearing it on any event let a `Metadata`
change 20ms later cancel the correction it was meant to provide.

Rejected: filtering zero in config. It needs track identity to distinguish a bogus zero from a valid
start, duplicating Supervisor knowledge in Lua. Handle the player response where it is read.

Rejected: polling `Position`. It adds a round trip per tick for values clients can extrapolate. The
recheck fires on a transition, not a cadence.

## 0167. A signal read inside a `:map` is not a dependency

`modules/bar/panels/media_panel.lua` called `chosen:get()` inside every map. The switch-player button
therefore changed the value maps would return without changing a declared dependency, so the panel
kept drawing the previous player until unrelated data moved.

One `computed({ obelisk.mpris, chosen }, ...)` now resolves the player, and every reader uses that
signal. `false` is the no-player value because a `computed` yielding `nil` has no value to hold.

The rule generalises: `:get()` inside a `:map` or `computed` callback reads an undeclared graph input
and is correct only for a value that cannot change while the map lives. `on_click`, `on_commit` and
`on_change` callbacks may read freely because they are not re-evaluated.

`just types`, `luac -p` and `obelisk check` cannot detect this. The code is valid and the scene
resolves; only a control that does nothing exposes it.

## 0168. Chromium's tray object lives on one of its several connections

ADR-0072 decision 1 keeps a tray item's registered name as the message destination, but wrongly says
Chromium dispatches property reads on the destination field rather than the owner. The decision stays.

Measured against Slack 699047 with destination and object path varied independently:

| destination | object path | `Get Id` |
| --- | --- | --- |
| `org.freedesktop.StatusNotifierItem-699047-1` | `/StatusNotifierItem` | fails |
| `org.freedesktop.StatusNotifierItem-699047-1` | `/StatusNotifierItem/1` | answers |
| `:1.2656` (its owner) | `/StatusNotifierItem` | fails |
| `:1.2656` (its owner) | `/StatusNotifierItem/1` | answers |

The destination does not matter; the path does. Slack holds two connections, `:1.2655` and `:1.2656`;
only the one owning the well-known name exports the object. The other returns "Object does not exist"
at every path.

Address the registered name because the bus routes it to whichever connection owns it. This avoids
guessing which connection a process uses. ADR-0072's accepted risk, a well-known name moving owners
between lookup and read, is smaller than that avoided risk.

This also explains the September observation behind ADR-0072: reads addressed to owner `:1.659` failed
because it was Chromium's other connection, not because destination fields matter.

Rejected: collapsing `ResolvedRegistration` to one name (~35 lines). The split is load-bearing.

Rejected: keeping `DEFAULT_ITEM_OBJECT_PATH` as the well-known branch's path. Slack's object is at
`/StatusNotifierItem/1`, so that default cannot answer; the registration-string split supplies the
real path, and the default now applies only to a `service` that names none.
## 0169. A lockout leaves evidence, or it is not a diagnosis

On 2026-09-08 the lock screen refused a correct password with `pam worker failed: i/o error:
early eof`. The worker exited without its outcome frame and left no inherited stderr, coredump or
journal entry. `faillock` was empty; the previous acquisition was `Success` minutes earlier; a later
attempt restored the session. The cause remains unknown.

1. A failed exchange reports how the worker died. `reap_process_group` already collects the exit
   status; `exchange_over` now includes its signal number or exit code. It cannot say why, but it
   separates "killed" from "returned non-zero", which is the fork the next occurrence turns on.

2. Layout errors carry the walk to the node, such as `column[0] > row[1] > text[1] > ...`, rather
   than only the surface name (ADR-0024).

Correction: a `:map` returning `nil` leaves the property absent, not `Integer(0)`.
`resolve_properties` skips nil-resolving signals, as ADR-0044 decision 1 specifies; a probe config
renders empty and raises nothing. `Integer(0)` is a real zero: a `delay`'s pre-change identity is
`0`, the `util.linger` bug. Suspect a signal without a value, not a nil return.

Not done: one bad property still discards the whole re-resolve, freezing the lock screen during
authentication. Partial application is a larger decision than this incident settles.

## 0170. A memo key is an identity, not an address

On 2026-09-08 the lock screen's keyboard label and wallpaper path both resolved to `Integer(0)`,
although their Lua functions return a string, `"--"` or `"!"`, and a path or default. ADR-0169
located the nodes but blamed an unvalued signal, which was wrong.

`EvaluationMemo` (ADR-0157) keyed computations by `Rc::as_ptr(deps)`. `computed()` and
`Signal::mapped` each allocate a fresh `Rc<Vec<Signal>>`, but the raw pointer keeps nothing alive.
After a computed is dropped, the allocator can reuse its same-sized address, so the memo serves its
dead value to the next computed. A layout pass continuously creates and drops computeds in every
`:map` inside a `list`'s `itemfn` and in surfaces rebuilt on each resolve. An eight-line Lua
reproduction reads a computed returning `0`, drops and collects it, builds one returning a string,
and gets `Integer(0)`.

The key is now a construction counter copied by `Signal::clone`: a clone is the same computed and
must share its entry. The counter is never recycled.

Any pass that freed a computed could serve a later computed a stale value of any type, silently and
intermittently. The lock screen exposed it because typed properties rejected an integer and
ADR-0169 named the nodes.

## 0171. Adoption tries the paths items actually use

ADR-0073 adopts bus items by walking well-known
`org.{kde,freedesktop}.StatusNotifierItem-PID-N` names. Without a
`RegisterStatusNotifierItem` argument, it guessed ADR-0031's default object path. That is the wrong
path for every Chromium application: Chromium uses `/StatusNotifierItem/1` for Slack. Until
ADR-0168's liveness probe, the guess produced a blank item rather than nothing, so the gap surfaced
as a duplicate-key freeze in the bar instead of as the missing icon it always was. After the probe
began rejecting non-responsive objects, Slack and vesktop vanished on every shell restart.

Adoption now tries `/StatusNotifierItem`, `/StatusNotifierItem/1`, and
`/org/chromium/StatusNotifierItem/1` in order, keeping the first that answers `Status` and reporting
all refusals if none does. An item at the last path costs three startup round trips.

The ayatana form, `/org/ayatana/NotificationItem/<id>`, is excluded because its final segment is an
application-chosen id. Those clients re-register on `StatusNotifierHostRegistered`; yerd returned
within the second after a restart on 2026-09-08. Other paths still need the connection introspection
ADR-0073 declined.

## 0172. An item is a connection and a path, the way KDE says it

Reading how the established hosts do this settled a question ADR-0031 left open. Qt's client, KDE's
watcher, Plasma's system tray, Quickshell and Noctalia v5 parse `service` the same way: a leading `/`
means the sender plus that path; otherwise it is a bus name with
`/StatusNotifierItem` as default.

KDE's watcher composes `QString notifierItemId = service + path;` and publishes it. Plasma rejects an
id without `/`. Registration resolves the pair once while the sender is known; downstream hosts do
not guess.

Ours resolved the pair and keyed the registry on it, then passed config only the unique name.

1. `RegisteredStatusNotifierItems` returned `":1.42"`, invalid to Plasma. It now returns
   `":1.42/StatusNotifierItem"`, as does `StatusNotifierItemRegistered`.

2. `TrayItem.id` was only the connection. Two items from one connection therefore shared an id, and
   a `list` with two rows and one key rejects the whole tray, causing the 2026-09-08 freeze.
   Chromium
   uses `/StatusNotifierItem/1` and `/StatusNotifierItem/2` because one process can export several.
   The id is now the sanitized name plus path, `"1.42/StatusNotifierItem"`. Icon spooling folds
   separators into a flat filename stem and doubles `_` first, preventing collisions.

Not taken from KDE: its watcher accepts every registration and lets `NameOwnerChanged` clean up.
ADR-0168 refuses objects that answer nothing, avoiding blank icons for items at another path. The
probe is optional because duplicate ids cannot reach config.

Amendment: `StatusNotifierItemUnregistered` is emitted now, from
`tray::registry::spawn_name_owner_changed_forwarder`, under the same `service + path` id
`RegisterStatusNotifierItem` announces. It is sent after the registry entry is dropped and its
spool files are reaped, so a stalled D-Bus write delays only the signal. Nothing of ours consumes
it -- our own tray reads the registry -- which is why announcing arrivals and never departures went
unnoticed; a second host on the bus kept every item that ever left.

## 0173. The notifications panel is the shell's status sheet, not a feed

`NotificationHistoryPanel.qml` opens with `WeatherWidget`, then `SystemInfoWidget`, and only then its
masthead with the bell, summary and list. Two thirds of the panel were missing: ours had only the
masthead and list, with the readout as a two-glyph pill in a settings toplevel the mirror lacks.

Restored:

1. `SystemInfoWidget` is the factory from `modules/bar/indicators/system_info.lua`, instantiated by
   `modules/bar/panels/notification_history.lua` as in the mirror. Each instance owns `expanded`.
   The settings toplevel keeps no second instance. Its `window {}` is the config's only one and its
   only exercise of a toplevel.
2. `Components/InfoBadge.qml` became `components/info_badge.lua` and carries the header's urgent
   count. `bluetooth_panel.lua` already had the same capsule as local `battery_badge`; it is now
   shared for six call sites, as in the mirror.

### What is absent, and why absent beats faked

The mirror's `SystemInfoService` shells out for GPU load, per-disk usage, uptime and boot time.
`obelisk.sysinfo` exposes only `cpu_percent`, `ram_percent`, `swap_percent`, `temp_cores` and
`temp_gpu`: "CPU, memory and temperatures", exactly as the capability table names it, and nothing
here proposes to grow it. So those tiles are absent. The panel uses swap as the memory tile's
second line, where the mirror prints `used / total`, and GPU temperature where the GPU tile stood.
That tile is conditional on `gpuTemp > 0`; with no sensor `temp_gpu` is `-1`. The collapsed summary
is `CPU`/`RAM`/`SWAP`, not the mirror's `CPU`/`RAM`/`GPU`/`DISK`.

`temp_cores` has one value per hwmon sensor, while `cpuTemp` is a package figure. The tile shows the
hottest sensor; averaging the list could include a cooler chipset probe.

### Polling has no off switch here

The mirror ref-counts `SystemInfoService.refCount` from `active`, so pollers run only while the panel
is open. The capability's `configure` sets an interval, and zero stops every reader rather than one
widget. Polling always is the choice: against never polling and leaving the status stale, two
`/proc` reads every couple of seconds is the cheaper mistake. `temp_interval` follows RAM at 5s
because the tile's second line is not watched.

### An unrelated swap this uncovered

`config/icons.lua` reversed `cpu` and `ram`: F035B is the pinned processor and F061A the DIMM stick,
as `SystemInfoWidget.qml` uses them. The old readout labelled memory "CPU"; nothing else referenced
either name.

### Still a deviation

`DateTimeDisplay.qml` opens the panel from the whole clock and puts `MinimalCalendar` in its hover
tooltip. Here the bell opens the panel and the clock opens the calendar as its own panel; a hover
calendar cannot be exercised in this session. Contents match; the opener does not.

## 0174. The clock is one control, and the calendar is a tooltip

`DateTimeDisplay.qml` is a `Rectangle` with a `Row` holding bell and clock and one `MouseArea`
covering both. Its click opens the notifications panel; `MinimalCalendar` is a hover tooltip under
the weather description, not a panel.

Ours split the control: the bell opened history and the date opened a calendar panel. The bar's
always-visible readout opened a month grid half the time; the system readout, greeting and feed sat
behind a two-character glyph. It now has one `button` over the pill opening
`notification_history`; `MinimalCalendar` is in `date_time.lua`'s tooltip and removed from
`panel_host.lua`'s list. The pill uses the mirror's third state, `border.color: panelOpen ?
activeColor : ...`, and rings while its panel is open.

### Tooltips stand down while a panel is open

The mirror gates this tooltip on `mouseArea.containsMouse && !panelOpen`. That gate is in
`components/tooltip.lua`, covering all seven slots and any panel; a tooltip in the panel card's space
would cover the requested sheet.

`MinimalCalendar` sizes to its month with `rowCount:
Math.ceil((firstDayOffset + daysInMonth) / 7)`, giving four to six rows. Fixed six-week sizing left
seven blank cells under September 2026. A `popup` surface has explicit size under `lua-api.md` § 6,
so height is a `Bound`, which is why that section accepts `integer|Bound`; the tooltip follows it.
Its vertical padding is `spacing.md`, not shared `xs`, because one- and two-line tips already count
`xs` in fixed height.

`NotificationHistoryPanel.qml` uses `readonly property int padding: Theme.spacingMd` and
`anchors.margins: root.padding`, sizing as `contentColumn.implicitHeight + padding * 2`.
`panel_card`'s `sm` top and bottom default versus `md` left and right put the first line on the top
edge. `panel_host.lua` now names padding once and derives `CARD_CHROME` for the animated height.

### Twelve-hour, decided rather than derived

`TimeService.qml` asks `Qt.locale().timeFormat(Locale.ShortFormat)` for an `AP` marker and chooses
`HH:mm` or `hh:mm AP`. Config has `os.date` but no locale, so the bar and tooltip seconds line use
`%I:%M %p`.

### A greeting the mirror does not have

The panel opens with the account's full name and `Tuesday 08th of September 2026 03:11 PM` above
the system readout. `NotificationHistoryPanel.qml` lacked both, showed a 420px sidebar, and used
`Tue 08 Sep` on the narrow bar; the panel spells it out.

Identity moved from `modules/global/lock.lua`'s block to `lib/identity.lua`, using `getent passwd` for
GECOS and `uname -n` for the host. Two readers require extraction; its `state` guard keeps reloads
from spawning the two subprocesses more than once per session.

## 0175. A process the user would notice stopping belongs to the session, not the generation

`process.run` gives a child the generation's lifetime, and `reap_generations_processes` kills its
group on every swap. That suits a helper that exits, not a screen recorder whose stop the user would
notice.

`Services/SystemInfo/ScreenRecordingService.qml` is 223 lines, about 180 of them a workaround for
Quickshell replacing singletons on reload. It orphans `gpu-screen-recorder` with a 900-character
`sh` script, checks `/proc/$pid/exe`, reads field 22 of `/proc/$pid/stat` for kernel start time,
and stores pid, start time, path and launch epoch in a lock file. Each signal repeats the probe;
pid alone can be recycled. A two-second `Timer` catches crashes. `PersistentProperties` and the
lock-file launch epoch reconstruct elapsed time and can disagree about paused seconds.

Copying that design was rejected despite it working on this machine and matching the mirror. `setsid`
is enough to escape our `killpg`, where Quickshell needed nothing, but the Supervisor does not restart
on config edits. It
already holds a `Child` for every `process.run`; no orphan liveness probe is needed.

1. **`obelisk.processes` is a roster capability, declared as `session_process { name, stop_signal }`.**
   It matches the `obelisk.storage`/`persistent_table` shape: config names the thing, the Supervisor
   owns it, and state returns by name. Unlike `storage`, which keeps a file config could read, this
   keeps a handle config cannot hold.

   It is not an option on `process.run`. `detached = true` would report exit to callbacks in a dead
   VM and return a handle nothing can re-find. Detachment without an owner is the same workaround.

2. **One task per running program owns its `Child` and is the only place that signals its pid.**
   `supervise` selects between cancel-safe `child.wait()`, re-armed after each request, and a
   request
   channel. The task signals before reaping, so the kernel reserves the pid. Signalling from the
   controller's map would reopen the pid-recycling window that start-time checks cover.

3. **The stop signal is declared, and shutdown uses it.** `SIGTERM` is the default but wrong for
   `gpu-screen-recorder`, which finalises its container on `SIGINT`; skipping that leaves an
   unplayable file. The grace is five seconds, not the usual 100 ms, because this long-running
   program needs time to close its output.

4. **stdio is inherited, not piped.** A session process outlives its generation, so no callback can
   receive its output. Piping would drop lines or require an owner across generations. The shell's
   own
   log is the honest destination, and a config that wants a program's output wants `process.run`.

5. **`start_error` is state, not just a log line.** Config waits on `running`. A command absent from
   `PATH` never sets it; without a readable reason, that looks like a slow start while the reason is
   only in Supervisor stderr.

6. **`start` on an undeclared name is refused rather than creating one.** Declaration makes a name
   exist, so a typo reads `nil` instead of looking like a program that never starts.

The wire name is `processes`, distinct from the off-roster `process`; they use different arms of
`main.rs`. A test pins both: `from_name("process")` is `None`, and `from_name("processes")` resolves.

The config will no longer need the launch script, lock file, `/proc` probe, liveness poll,
restore-on-restart path or split elapsed-time accounting. It will use `rec.running` and
`rec.started_at`.
## 0176. The recorder is argv, a file name and pause arithmetic; everything else was the lock file

`ScreenRecordingService.qml` is 223 lines. `lib/screen_recording.lua` mirrors it in about 250, but
ADR-0175 deleted the mirror's subject. The 900-character launch script, `/proc/$pid/exe` check,
kernel start time, lock file, re-probe before every signal, two-second liveness poll, and
restore-on-restart path are gone. The remaining configuration is argv, the file name, and pause
arithmetic.

The panel and indicator are `ScreenRecorderPanel.qml` and `ScreenRecorder.qml`.

### Where this deliberately leaves the mirror

1. **`-w <WxH+X+Y>`, not `-w region -region <WxH+X+Y>`.** The installed gpu-screen-recorder
   deprecates `-region` and fails with `gsr_encoder_receive_packets: failed to write frame index 1
   to muxer, Invalid argument (-22)`, writing nothing. The same geometry through `-w` records
   cleanly.

2. **The exit status picks the notification.** `_clearRecording(true)` announces "Recording saved"
   however the recorder ended. Observed live: a bad `-a` argument killed it at once and the popup
   offered to play a file that did not exist. `gpu-screen-recorder` handles `SIGINT` by writing the
   container index and exiting 0, so zero offers the file and any other status reports failure with
   its code.

3. **Three mouse buttons on the indicator.** `components/icon_button.lua` guards left-click only,
   matching the mirror. The two captures differ only in extent, so one click each avoids a panel
   round trip; the panel still labels them. The escape hatch is `on_button`, not `on_activate`.

4. **Four buttons in two slots.** `OButton` binds `bgColor` and `variant` live; `action_button`
   chooses its grounds from a static `tone`. Making `tone` a signal means mapping rest, hover,
   border and ink through it, for one caller. An invisible node takes no size or spacing, so each
   state keeps the same row, one label, one tone, and one job.

5. **The settings section stays open across a close.** `onIsOpenChanged` collapses it, matching
   `modules/bar/indicators/system_info.lua`, the config's other expandable section. There is no
   close edge for reset without making `lib/ui_state.lua` require a panel back.

### Components that grew, and why each was the mirror's own parameter

`panel_header` gains `accent`. `PanelHeader.qml` has `property color accent`; the old boolean
`active` cannot distinguish a live capture, `critical`, from a ready one, `activeColor`. `info_badge`
ink follows a live ground because `badgeColor: paused ? warning : critical` changes peach to red
mid-capture. `action_button` gains `danger`, `height`, and a `glyph` slot. `panel_toggle_card`'s
icon and height become optional because a frame-rate tile has no glyph, and
`modelData.icon ?? ""` would draw an empty line.

### Every glyph on the bar was a third too large

`components/icon_button.lua` defaulted its glyph to `theme.icon.lg`, despite claiming it matched
`iconSizeFor("md")`. `IconButton.qml` defaults `size: "md"` and bar indicators do not override it:
the mirror uses `iconSizeMd`, `s(18, 14)`, while `icon.lg` is `s(24, 18)`, the mirror's
`iconSizeLg`. Every extracted bar circle therefore drew an oversized glyph. Filled squares exposed
the error first.

### The hole, and the one thing not built

Pause arithmetic is `state`: it survives an in-place reload and resets on a generation swap, after
which paused seconds count as recorded. The mirror has the same hole across a Quickshell restart; a
debounced disk write per pause is not worth closing it.

`IPC.qml`'s `rec toggle` has no equivalent. `obelisk set` writes a value and a reader re-renders,
but starting a recording is a call. The only config hook that runs code is a capability's `on_change`;
on `obelisk.system` a keybind answers up to a second late. This remains a roadmap item.

A live capture paused at `1:47` for seven seconds, resumed, then read `1:51` four seconds later.
The stopped file was 9.3 MB and `ffprobe` reported `duration=112.905512`; `SIGINT` closed the
container and gpu-screen-recorder's duration agreed with the arithmetic within two seconds.

## 0177. The bar draws glyphs in the body font; only panels use the icon font

The private-use characters extracted from `Modules/Bar/Indicators/*.qml` match `config/icons.lua`
for 25 of 26 entries; `wallpaper` is the exception. Size was already corrected by ADR-0176.

`Config/Theme.qml` declares two faces:

    readonly property string fontFamily:     "CaskaydiaCove Nerd Font Propo"
    readonly property string iconFontFamily: "JetBrainsMono Nerd Font Mono"

The split is bar versus panel, not glyph versus text. `IconButton.qml`, `NetworkIndicator.qml`,
`DateTimeDisplay.qml`, and `BatteryIndicator.qml`'s `OText`s use `fontFamily`; `PanelRow`,
`PanelHeader`, `PanelToggleCard`, `OSDCard`, `AppLauncher`, and `LockContent` use `iconFontFamily`.
`components/icon_button.lua` passed `theme.icon_font` to every bar circle, so the codepoint was
right but the face was wrong. `components/glyph.lua` needs no change: its callers are the panel
components. ADR-0144's rule that a glyph uses the icon font is narrower than stated.

### The battery pill, which the comparison also settled

1. **Green for a healthy battery.** `batteryColor` is `critical : warning : Theme.activeColor`.
   Green was a fourth state absent from the mirror, so it is removed.
2. **A fill tinted to 38%, and one readout colour.** Full-opacity accent matches the other lit
   controls, so the tint is removed. The readout uses
   `textContrast(percentage > 0.6 ? batteryColor : bgColor)`: at 60% the text centre crosses from
   the fill onto the pill. Both lines are `bold: true`.
3. **The charge glyphs were swapped.** `isPendingCharge` is tested first and gets the bolt;
   everything else on mains gets the plug. Charging therefore draws the plug, while a battery at a
   charge limit draws the bolt. The mirror uses that order; ours did not.

The power glyph measures 13x15px here against the mirror's 14x16, confirming the size and pointing
to the font face.

## 0178. A tween that only changes what a node paints does not lay the tree out again

ADR-0145 made a compositor frame callback the tween clock and `Scene::tick` the frame. That tick
cloned the retained tree, built a fresh taffy tree, re-parsed every `LayoutStyle` and `PaintStyle`,
solved, and measured. `opacity`, `background`, `border_color`, `foreground`, and `radius` are read
by neither `taffy_style` nor `measure_for`, whose text inputs are content, size, family, and
wrapping. `dev-config` has `background` in eight `animate` blocks, `border_color` in four, and
`width` in five.

If every running tween names a paint-only property, `node::advance` writes displayed values into
the retained map and the node re-derives its opacity and parsed paint in place. No clone, solver,
measurement, or geometry publish is needed. `width`, `padding`, and a leaving node whose exit drops
it still use the existing relayout path.

`transform` stays on the layout path although the solver ignores it. ADR-0149 maps the pointer back
through a node's inverse transform, so input regions must be rebuilt with it. It stays on the layout
path until something rebuilds those regions without a full pass.

**The clone was rollback, and the fast path still needs one.** `node::advance` may write a value a
parser refuses: a spring can overshoot, and `parse_opacity` rejects values outside `[0, 1]` rather
than clamping (ADR-0068). Working on a clone made refusal free because the half-advanced tree was a
copy. In place, a refused value left in the retained map is re-read by the next pass and fails too,
turning one bad frame into a scene that stops updating. The fast path saves the values it is about
to move and restores them on refusal, bounded by that node's tweens rather than its subtree's
properties.

**`Scene::tick` returns the instances it advanced, not whether any did.** The poll loop used to
repaint every mapped surface after any resolved turn, rebuilding display lists only to reject them
as equal. The tick records touched trees before advancing them, because the frame ending a tween
shows its target even though the tree is no longer `animating`.

Amendment (2026-10-07): a paint-only tick writes opacity, transform, shadow and effect samples
straight into the parsed style (`animate/typed.rs`) instead of the map, which saved a Lua table and
a parse per tween per frame: 13% fewer instructions on an effects-heavy bench. The map lags while
`Tween::shown` holds a sample; a retarget eases from `shown`, and any other reader gets the map
synced first. A sample is committed only after the style accepts it, so a refused one leaves the
previous frame in both.

**A mid-tween surface whose list is unchanged commits without drawing.** The commit makes the frame
request effective, but identical pixels need no redraw. A hold, lead-in `delay`, or step easing on
one value costs a commit instead of make-current, clear, draw calls, and swap.

Measured on the real `dev-config` during a continuous keyframe tween, debug build, 60Hz, idle
machine: tick turns fell from p50 4.98ms / p90 6.27ms / max 30.41ms to p50 1.42ms / p90 2.15ms /
max 3.83ms. Turns over the 16.6ms frame budget fell from 2 in 2959 to 0 in 2670. Every dropped
frame after the change was a full capability pass.

Rejected: replacing the whole-scene rollback clone at `Scene::apply_admitting` with borrowed
preparation. It measured p50 0.38ms against a p50 10.79ms pass, about 4%, so the ownership and
staging were not worth the risk.

Rejected: per-surface dirtiness instead of ADR-0044 decision 2's single flag. It needs the sources
each surface reads, but config getters are arbitrary Lua and may read the clock or a mutable upvalue.
That requires a reactivity contract or conservative fallback.

Rejected: using the frame callback's `time` instead of `Instant::now()`. It is milliseconds against
an undefined epoch, needs wrap handling and a multiple-surface rule, and the presented-frame step
already measured p10 16.34ms / p90 16.83ms. Its target is only the residual 2.9% of outlier steps.

**Amends ADR-0152.** A sequence's `resting` flag is re-derived from the clock used by the pass, not
carried from the tick. `delay` sits beside the motion in the spec, so a played-out run handed a fresh
`delay` still matches as the same list and carries `resting = true` across; `advance` skips a resting
tween and `animating` does not count one, so nothing asks for the frame that would start it and the
run stays on its old last frame. Under one monotonic clock, a counted sequence that is done stays
done, so re-deriving costs nothing and differs only where carrying was wrong.

**What this does not fix.** The first frame revealing a large surface still costs 204ms for the
update panel, 97ms then 50ms for the notification area, versus 5.84ms for later panel tween ticks.
The cost survives surface recreation. The repaint phase still spans mapped surfaces, EGL binding,
swap, and `ImageCache::upload_landed`, which charges landed background decodes to the first surface
that paints.

## 0179. A dev build optimizes its dependencies, because the frame is mostly their code

ADR-0178's first update-panel frame cost 204ms, versus 5.84ms for later ticks. Splitting
`layout::paint::execute` by draw kind found text drawing at 272.8ms of a 301.5ms frame,
`ImageCache::upload_landed` at 0.0ms on every frame, and `draw_clipped` at 37.1ms on the cold frame
and about 0.3ms elsewhere. femtovg rasterizes each glyph and size into its atlas on first use;
the `TextPainter` and warm atlas outlive the surface. `draw_clipped` has no cold/warm distinction,
so its proposed pool is not worth adding. Layout measurement uses the cosmic-text worker, while
paint hands the string to femtovg separately.

Workspace code was not the cost. Building dependencies at `opt-level = 3` while workspace crates
remain unoptimized reduced first paint from 272.8ms to 9.3ms and a 5162x2160 wallpaper decode from
9636ms to 162.7ms, within about 1.5x of release. The one-time dependency build took 3m52s; an
incremental workspace rebuild stayed at 0.7s. ADR-0178's measurements are `dev` comparisons, not
release-shell comparisons.

Rejected: warming the atlas by drawing chrome text before display. It moves the cost to startup,
needs a config-synchronized warm list, and misses runtime-generated text.

Rejected: setting `opt-level` on workspace crates too. Debugging workspace code is the point, and
its code was not the expense.

Still open: the wallpaper. It costs 162.7ms in dev and 114ms in release on the render thread at
startup and every change because `Load::Inline` is the default chosen by ADR-0122 decision 2, and a
wallpaper box exceeds `image::thumbnails::size_for`'s largest thumbnail. Decoding costs 40.7ms and
resizing 11.1 megapixels to 3.4 costs 54.5ms, so there is no scale-on-decode shortcut: a 5162x2160
image covering a 1920x1200 box needs 2868x1200, while the next DCT step undershoots. Move the work
off the frame rather than optimize it; the tradeoff is a blank first frame.

Amendment (ADR-0180): closed. `retain` moves it off the frame without the blank by drawing the
picture already held until the replacement lands. A cold start still shows the panel's ground while
the first file decodes because nothing exists to retain.

## 0180. An `image` can hold the picture it already has while the next one decodes, because the alternative to a stalled frame was a blank one

ADR-0122 left the wallpaper without `async`: a complete first frame beat a fast one. ADR-0179
measured 162.7ms of dev decode and 114ms in release at every wallpaper change. Enabling `async`
moves decode off the frame but flashes the panel's ground because it draws nothing until landing;
leaving it off keeps the stall. Nothing in between existed because a pending image had no memory of
what it drew last.

1. `retain = true` on an `image`. While the resolved `source` has no texture, the node draws the
   last source that had one. It is opt-in: a picker tile changing files must not show the previous
   picture, while a wallpaper should.
2. Store the memory in `ResolvedNode::displayed_source`, carried across passes beside `tweens`, not
   in an `ImageCache` node table. The cache is keyed by path, box, and file version and cannot know
   which node drew a source.
3. `ImageCache::poll` already names files whose pixels arrived, and `App` invalidates every list
   drawing one. `Scene::note_landed_images` reads that list one line earlier, so the existing
   repaint
   builds from the source the node has caught up to. No second readiness channel or restructuring
   of `paint_surface` around its list-equality check is needed.
4. The cover reaches the display list only while it differs from `source`, preserving ADR-0063's
   repaint skip once settled. It is pinned for `ImageCache::trim` at its drawn box, or the 16MB idle
   budget can free the texture covering the gap.
5. A decode failure keeps the old picture. `Load::Background` returning `None` covers decoding,
   failure, and pool refusal; all three mean "show what you have". The cache already logs failure
   once.
6. `retain` is inert under `Load::Inline`, which finishes before drawing. It is accepted without
   `async` because `async` is a signal-valued property a config may flip.

The node must survive source changes, so the wallpaper `image` gets a stable `id` and puts the path
in `source`. An image keyed by path becomes a new node each time and has nothing to retain. That is
right for picker tiles and wrong here.

Rejected: starting the transition from the scene by giving `Scene::apply` the cache. Layout and
paint share a thread, but the cache reference would cross a file whose paint properties are parsed
once per apply and read every frame. The cue already exists.

Rejected: making retention the default for every `async` image. It suits a wallpaper and breaks
album art.

This closes ADR-0179's open item without a transition. A cross-dissolve needs the same landing frame
to start.

## 0181. A `transition` crosses an image from the picture it is holding to the one that landed, and femtovg draws the dissolve because two draws is all a dissolve is

ADR-0180 swapped the held picture for the landed one in one frame. The planned GL stage would port
the reference config's six `.frag` files and fall back to a cross-fade. The fade needs no GL: it is
one of those six effects and the two draws are its implementation, so it comes first.

1. `transition = { duration, easing }` on an `image`. It implies `retain`, because a dissolve needs
   the held picture as its outgoing endpoint. Writing both would permit inconsistent config.
2. No `effect` key yet. Cross-dissolve is the only effect until masks arrive. Unknown keys are
   refused, so `effect = "Wipe"` fails instead of silently selecting a fade.
3. The run is `ResolvedNode::dissolve`, holding the outgoing source, start instant, and eased
   progress. `displayed_source` has moved to the incoming at landing, so the outgoing needs its own
   storage.
4. Progress is stored on the node, not read from the clock during paint. The display list is built
   once and compared for equality, so a clock-read value would defeat the skip.
5. It advances in the paint-only walk outside that walk's `!node.tweens.is_empty()` gate and is
   dropped when its duration ends. It counts for `animating`, asks for another frame, and is not
   tested by `tick_is_paint_only` because it changes only alpha and ADR-0178 can carry that change
   in place. The old placement behind the tween gate left an image with only `transition` frozen at
   progress zero; a test now ticks exactly that node.
6. The outgoing stays at full alpha while the incoming fades over it. Two source-over draws at half
   alpha compose to three quarters, exposing the ground through the missing quarter. The bottom
   layer never fades.
7. One `Draw::Image` field carries both the ADR-0180 cover and dissolve source. A node does not draw
   both at once: the cover exists while `displayed_source` differs from `source`, and a dissolve
   starts when they match. Both are pinned for `ImageCache::trim`, or the outgoing is freed
   mid-cross.

Not built: a queue of parked sources. A mid-dissolve change replaces the run on the next landing,
matching the reference config's one-slot `pendingUrl`. Also not built: holding an incoming decode
until the current dissolve ends. The pool is bounded and the cover stays visible, so ordering gains
nothing.

Rejected: shipping the atomic-swap placeholder and drawing the fade in the shader stage. It is more
code before the two `draw_file` calls that already implement the fade, leaving a commit whose only
visible effect is no change.

Rejected: expressing the dissolve as a `Tween` on a synthetic property. Tweens write to the retained
property map, which `paint_style` re-reads and `lua::nodes` validates names against; a private key
would collide with a future config key.

## 0182. The pin set is what a mapped surface shows, not what it last painted, and the texture budget is a property of the displays

ADR-0181 made picker thumbnails blink during wallpaper changes. `ImageCache::trim` reported:

```
trim resident=25807KB budget=16384KB pinned=2 evicting=33 first="kitty.svg"
```

The two wallpapers were pinned; the 54 thumbnails on the visible picker were counted idle.

1. `forget_painted_lists_drawing` cleared `last_painted`, which is also the pin set read by `trim`.
   A `stale` flag now forces repaint while preserving the list for pinning. The clears for a
   destroyed surface or fresh EGL surface remain, because those pixels are gone.
2. The bug was harmless for a single landing because the surface repainted in the same turn. A
   wallpaper mid-dissolve repaints every frame while `trim` runs, so thumbnails were evicted,
   decoded, landed, and unpinned again.
3. `TEXTURE_BUDGET` becomes `wayland::output::texture_budget`: one physical-pixel RGBA screenful
   per output, floored at the old 16 MB, recomputed when outputs change.
4. `ImageCache` receives the number instead of deriving it. Display geometry determines the working
   set; the cache only knows paths and pixel boxes.

The constant was measured on one 1920x1200 laptop against one 54-file picker. A single 4K
wallpaper is 33 MB, so it can exceed 16 MB permanently; three monitors changing wallpapers were
never represented. Display geometry scales with each texture's drawn box.

Rejected: raising the constant. It moves the cliff to the next display size and still needs the
geometry already available.

Rejected: skipping eviction when pinned entries alone exceed the budget. `victims` would evict all
idle entries and remain over budget. With correct pins there is no consumer for that behavior; fix it
when one appears.

## 0183. Readiness is what a paint drew, not what a decode landed, because only the draw holds the key

ADR-0180 used `ImageCache::poll`'s landed-file list as readiness, but that answer is wrong in three
cases:

- `poll` pushes a path for a **failed** decode as for a successful one (`image/mod.rs`), so the node
  dropped its retained picture despite ADR-0180 decision 5.
- A source already in the cache never lands, so it triggered no move or dissolve.
- A landing names a **path**, while the cache key includes path *and* box. A thumbnail decode could
  therefore declare a full-size image ready when no full-size texture existed.

1. `layout::paint::execute` returns the `image` nodes whose named source it drew, and
   `Scene::note_drawn_images` moves those nodes on. The draw holds the exact key and distinguishes
   failed, cached, and fresh sources. `poll` becomes only a repaint cue.
2. `Dissolve` carries both endpoints. A third source arriving mid-run no longer swaps the
   destination under it and removes its pin. A successor waits and crosses from where the current
   run leaves the node, one slot like the reference config's `pendingUrl`.
3. A transition covering a gap draws the incoming at zero before proving its texture. Readiness now
   asks at the alpha where the cross opens, so the first frame with the texture draws it whole,
   snaps back to the outgoing, then crosses.
4. `animating` is re-read after the report. A dissolve starts during paint, after the decision to ask
   for another frame; this avoids the ADR-0181 tween-gate mistake.
5. Progress is clamped where stored. `Easing::apply` clamps input, not output, so Back, Elastic, and
   Bounce can leave `[0, 1]`; this value is an alpha, not a property parser input.
6. `DisplayList::drawn_images` pins the box under which the cache entry is drawn through shared
   `image::cache_box`. A vector key is squared, so an SVG drawn at 200x40 could pin 200x40 against
   an entry at 200x200 and `victims` would miss it.
7. `CACHE_CAPACITY` evicts the least recently asked-for entry, not the oldest insert. This path
   never sees the pin list, and the oldest entry is typically the wallpaper. The insertion-order
   queue is deleted; `last_hit` ties break by insert order now that `insert` takes its own tick.

Amends ADR-0181 decision 7. A node can cover a gap and have a dissolve active when a third source
arrives, but they never need drawing at once; the run owns the frame until it ends.

Amends ADR-0182 twice. `texture_budget` no longer multiplies by `scale`: `App::paint_surface` builds
and executes every list at scale `1.0`, so `ImageCache` boxes are in `Screen::width` units and the
old calculation budgeted four times a HiDPI output's capacity. Also, the budget is not an allowance
for idle textures beyond surfaces. `trim` compares total resident bytes and evicts only unpinned
entries, so a pinned working set over budget leaves it evicting everything idle and still over.

Not fixed:

- The two source-over draws are exact for opaque images at `opacity = 1` and approximate otherwise.
  Transparent incoming pixels show the outgoing through them, and node `opacity` below 1 reads
  denser mid-cross than at either end. Exact mixing needs one offscreen target per frame or the
  shader stage. A per-frame full-screen target is not worth adding before that stage.
- A pool-capacity refusal retries on the next paint, but an unchanged list can skip that paint
  indefinitely. Retention leaves the old picture up, so this is a stall, not a blank. Retry when
  capacity frees.

## 0184. A transition's effect is a config's fragment shader, because the reference's six were never Quickshell's

ADR-0181 left five effects for a GL stage with engine-owned names such as `effect = "Wipe"`. The
reference's six `wp_*.frag` files are in `~/.config/quickshell/`, the user's directory; Quickshell
ships `ShaderEffect`, and the shaders are user code. ADR-0055 already rejected a `wallpaper`
capability and wallpaper-specific Rust code, so a `Wipe` arm repeats that mistake.

1. `transition = { duration, easing, shader, params }`. `shader` is an absolute path named through
   `obelisk.config_dir`, as the default wallpaper is. Omit it for cross-dissolve. The engine ships no
   effects; `dev-config` ships five samples.
2. The engine owns the vertex stage, prelude, and epilogue. The prelude declares the contract and
   sampling helpers, then `#line 1` makes compile errors point into the config. It `#define`s the
   config's `main` to `obelisk_effect`; the engine's `main` calls it and multiplies the result by the
   node's `opacity`. A config shader cannot be trusted to preserve the node's inherited `opacity`.
   Documenting that rule and trusting the config would be a promise without a mechanism.
3. The CPU fits each endpoint and hands over a rect, not a normalised plane. The shader does not
   repeat fit arithmetic or disagree with ordinary image drawing, and nothing renders twice. The
   ported files are about 20 lines each because the reference's `sampleWithFillMode` prelude is
   unnecessary.
4. `params` are named floats, all set on every draw. Otherwise programs sharing a shader inherit
   each other's uniforms; omitted parameters are zero.
5. Programs are keyed by path and file version. Editing an effect recompiles it and un-refuses one
   that failed to build, so reload replaces restart.
6. Every texture is premultiplied at upload. `image` decodes straight alpha while `resvg` decodes
   premultiplied; a shader cannot receive both conventions. Multiplying after sampling fails because
   lookup filters between texels first, interpolating hidden straight-alpha colour.
7. Failure falls back to cross-dissolve. Compile, link, non-float parameter, and quad failures log
   once and fall back. This is why the dissolve preceded the stage (ADR-0181).

The stage flushes femtovg, captures and restores changed GL state, draws one quad, and never binds
framebuffer zero. It applies scissor because femtovg's path clipping does not clip this quad. The
quad carries the node affine and target origin computed on the CPU.

Not claimed: containment. A shader that loops forever hangs the GPU and session. Config shader code
already has the trust level of `process.run`, with a worse failure mode.

Not fixed: the fallback dissolve remains two source-over draws, exact for opaque endpoints at full
opacity and approximate otherwise (ADR-0183). An engine-owned exact fallback is the next step, but
putting this new stage on every transition now is the documented limit.

Rejected: `effect` as either a built-in name or a path. One field with two meanings reads as a menu
with an escape hatch and must answer which names exist forever.

Rejected: a general shader node over an arbitrary subtree. Two endpoints and progress are a stable
contract; an arbitrary subtree needs offscreen targets, clip interaction, and defined inputs.
`docs/roadmap.md` keeps it parked.
## 0185. A request the image cache drops has to say so, because the retry is a paint and an unchanged surface never paints again

`ImageCache::image` drops requests when the pipeline reaches `MAX_INFLIGHT_DECODES` or its job
channel is full. The old retry assumed that "the next paint asks again", one retry per frame. It
does not:
`paint_surface` returns before `execute` when the display list equals `last_painted` and the surface
is not `stale` (ADR-0063). An unchanged wallpaper therefore never asks again.

Two halves are needed and neither is sufficient:

1. **A frame callback**, so a turn happens at all. `take_deferred` is read straight after the
   surface's own `execute` and carried into `animating`.
2. **The surface staying `stale`**, so that turn's paint does not skip on an unchanged list.

Arming the callback only sets `animation_frame_due`; it advances no tween, so `Scene::tick` names
nothing and tick-based repaint selection reaches nothing. `stale` is therefore its own repaint
reason, and `narrowed_repaint_targets` must include it rather than narrow it out by tree identity.

A `Pending` entry evicted for capacity or budget leaves the pool's `wanted` set; the worker skips it
and sends no result. A surface holding a `retain` cover would wait forever. Cancellations therefore
drain through `poll`, whose existing meaning is "these files changed, invalidate the lists that draw
them", alongside landings.

A poisoned `wanted` lock is separate from a full one. `std` poisoning is permanent, so retrying every
frame would spin forever; capacity clears and owes a repaint, while poison says nothing.

The admission gate is a method, and repaint narrowing a free function. `image` needs a GL canvas and
`TrackedSurface` holds Wayland objects, so neither is testable directly. This follows `victims`
(ADR-0123).

Tests cover the refusing ceiling, consuming the flag, one invalidation for a cancelled decode, and a
stale surface surviving narrowing to a different tick. The main loop's outer gate, where a stale
surface makes the turn reach a repaint, is verified by reading `wayland/mod.rs` because it needs a
compositor.

Amendment, ADR-0192: reading it was not enough. The gate was right and the branch under it was not,
and the decision is extracted and tabulated there for the same reason `narrowed_repaint_targets` was
extracted here.

## 0186. The engine's cross-dissolve is a shader like any other, because two source-over draws are not a cross-dissolve

ADR-0181 built the dissolve from two femtovg draws: the outgoing at the node's `alpha`, then the
incoming at `alpha * progress`. ADR-0184 added a shader stage for config effects but left those
draws as the fallback, "exact for opaque endpoints at full opacity and approximate otherwise".

At `alpha` 0.5 and `progress` 0.5 the pair composes to 0.625 opacity where 0.5 is correct. A
transparent incoming pixel also keeps the outgoing pixel underneath it.

The engine now owns [`FADE`], written and assembled through the same prelude and epilogue as a config
effect. Textures upload premultiplied (ADR-0184), so `mix` of the endpoints is the composite; the
epilogue applies node opacity once. Sampling is consistent with and without effects.

A config shader that will not build falls back to `FADE`, not the two draws. Losing an effect is not
a reason to lose correct compositing.

The two draws remain for no GL context, an endpoint without a texture, or an engine shader that will
not build. The first is the test harness; the others are real.

Every transition now pays `canvas.flush()`, GL state capture and restore, and one quad. An opaque
wallpaper at full opacity used to pay two fills and already be correct; ADR-0184 left this alone for
that reason. The stage now runs constantly, so faults surface without a config effect.

Not tested by construction: the composite itself. The stage needs a GL context and the paint
harness has none, so this is verified live -- a translucent image mid-cross over a known ground,
measured against the value the arithmetic predicts, with the old code as the control.

## 0187. What fits is a property of the decode pool, not of one worker's share of it

`MAX_DECODE_ALLOC_BYTES` was 64 MiB passed to `image::Limits::max_alloc`, while its doc made the pool
ceiling 64 MiB times `MAX_DECODE_WORKERS`, or 256 MiB. A 6024x3401 wallpaper decodes to 78 MiB,
inside 256 MiB but above a 64 MiB quarter, so it was refused while three quarters of the budget sat
idle. Its file was only 380 KB on disk.

The ceiling is unchanged. Where it is enforced moves: `Budget` is a byte count shared by the pool,
a worker waits until its decode fits, and the permit is RAII because `decode_raster` has a dozen
`?` exits and every one has to give the bytes back.

Details that are the whole difficulty:

1. **The size comes from the decoder, not dimensions.** `total_bytes()` is exactly what `max_alloc`
   checks. `w * h * 4` is wrong both ways: 16-bit needs `w * h * 8` and would be admitted at half
   its
   cost; the RGB8 JPEG needs `w * h * 3` and would be charged a third more.
2. **One decoder answers and works.** `into_dimensions` reads a whole JPEG, 8.7 ms against a PNG's
   27 µs here. A second reader would pay that twice.
3. **Probe after source selection.** A covering cached thumbnail returns before opening the source;
   an SVG rasterizes to `box_px`. Charging before dispatch would queue a 256-pixel thumbnail behind
   a wallpaper.
4. **An empty budget admits any decode.** No waiters can wait only on each other. A single decode is
   still refused above `DECODE_POOL_BYTES`, admitting one *at* the ceiling but not above it. Without
   that refusal, an 8192x8192 16-bit source would run alone at 512 MiB, twice what four workers can
   reach.
5. **An inline decode charges but never waits.** It runs on the Wayland dispatch thread; waiting
   stalls dispatch, Supervisor reads and input. It is counted for worker accounting and allowed
   through.
6. **A worker rechecks wanted after waiting.** An entry can be evicted while it sits in `acquire`.

The bound counts the decoder's output while it produces it. `decode_raster` scales and converts
alongside the charged buffer; a finished decode holds pixels in the result channel until `poll` and
in `landed` until paint uploads them; an inline decode charges without waiting. High-water therefore
exceeds `DECODE_POOL_BYTES` by the largest of those amounts. The upgrade path is holding the permit
until `upload_landed` consumes the pixels, with the permit travelling with the result.

Tests cover the pure admission rule and deadlock case, permit return and waiter wakeup on every
decode exit, eviction during the wait, and the 78 MiB case end to end. The fixture is a solid colour
at the real dimensions, 400 KB on disk and 19 ms to encode: the decoder charges dimensions, not
entropy.

Amendment, ADR-0193: the thumbnail reader's `Charge::Free` claimed a bound this pool never checked.

## 0188. A program handed to the user is let go of, not merely put in its own process group

`applications.launch` and `open_url` used `spawn_group_leader` and dropped the handle, calling that
detached. A process group is not detachment: the program remained a direct Supervisor child and one
registry entry away from reaping on config reload.

`spawn_detached` does the real work: `setsid` in the forked child, fork again, and exit the
intermediate immediately. The orphaned grandchild is adopted by `init`. Calling `setsid` before the
second fork prevents it acquiring a controlling terminal, since only a session leader can.

Its three standard streams go to `/dev/null`; inherited streams would let it write to the shell's
log after it stopped being related to it.

The config API is `process.detach(cmd, args)` beside `process.run`. They are separate actions because
`run` has a handle, two pipes and an exit code, none of which survives detachment. A
`detached = true` flag would make three of `run`'s four arguments meaningless and leave
`ProcessHandle:kill` pointing at an unnameable process. `detach` returns nothing, retains no callbacks
and registers nothing to reap.

The config cannot kill, wait on or read a detached program. That is required for an editor opened from
the launcher to outlive a config edit or shell exit.

The program writes its own `$PPID`, which must not be this process. `spawn_group_leader` fails that
assertion.

## 0189. A submit reaches `on_submit` before the `on_change` that reports the field clearing

Enter on a `textfield` empties the buffer and reports `on_change("")`. That report used to precede
`on_submit`, so the config received the empty field first.

`dev-config`'s launcher derives selection from its query. Typing `calc` and pressing Enter ran
`on_change("")`, rebuilt results for the empty needle, then ran `on_submit`, launching the first
entry of the full list, Avahi SSH Server Browser, for every query.

The list had already been rebuilt against the empty query before drawing, making this look like
"Enter ignores the selection". No error or callback failure occurred; `on_change` reported the right
text on every keystroke.

Submit carries the user's intent and goes first. The clear follows and still delivers the empty string
because the field is really empty by then. Only the order changes.

The delivery is a free function rather than four blocks in the key handler, whose whole `App` cannot
be tested. Two tests pin it: a submit delivering
`on_submit("calc")` then `on_change("")` in that order, and an ordinary keystroke still reporting
its text through `on_change` alone.

The running config showed the ordering bug; the config itself was correct.

## 0190. A config declares how long its lock screen takes to leave, and the Supervisor still owns the leaving

`LockScreen.qml` animates in and out. Its exit is two 147ms stages, ending with
`LockService.finalizeUnlock()`; QML holds and releases the lock.

That shape cannot be copied. ADR-0042 deliberately gives `obelisk.lock` no `unlock` action: a Lua
callback or `finalize_unlock` would create a one-click path past PAM. It would also let a config
exception or unfinished animation leave the lock up after the correct password.

The config declares its duration once with `("lock", "set_unlock_animation")`; the Supervisor
schedules release when PAM answers. `LockState.unlocking` reports that window, and config code cannot
extend, cancel or fail to end it.

The delayed release names its acquisition. `record_authentication` refuses a PAM answer for a lock
no longer on the glass, but a timer can outlive that check and release a later lock. It therefore
re-reads the acquisition and `unlocking` before sending, and does nothing if either changed.

Runtime shutdown inside the window drops the sleeping task and leaves the compositor locked after a
correct answer. The window is at most 600ms, but the hole is real. The fix is to hold the pending
release in `main.rs`'s loop and flush it on shutdown.

`MAX_UNLOCK_ANIMATION` is a 600ms ceiling. A ten-second request would look like a hung shell while
the user is authenticated. A malformed argument means no animation rather than refusal, so the lock
still comes down.

The entry animation was broken. `dev-config`'s lock used `animate`'s `from` (ADR-0146), which applies
only when a node has no displayed value. Its subtree outlives the lock, so the card already had
`opacity = 1`; locking was instant.

Both edges use a computed `up` flag, meaning the compositor granted the lock and PAM has not
answered. It drives opacity and scale in both directions on an existing node. It is keyed on
`active`, not surface existence, because `ext_session_lock_v1` withholds `locked` until every output
has presented a frame; a fade during that handshake would finish before the screen appeared.

Every lock ending shuts the window, including a relock during one. An idle timer may fire while the
last unlock plays, and the new lock screen must not start in its exit state.

## 0191. A list's frame time is set by the length of its source, and the viewport that would fix it is invisible to the stage that builds the items

Measured on a cached re-apply, six nodes per row, one text
(`layout::scene::tests::list_pass_cost`, release):

| rows | p50 |
|---|---|
| 12 | 0.53 ms |
| 50 | 1.70 ms |
| 125 | 3.98 ms |
| 500 | 15.1 ms |

The cost is linear, about 32 us per row. Twelve rows fill one wallpaper-picker viewport; 125 rows
represent 500 wallpapers at four per row; 500 rows represent 2000 wallpapers and exceed the frame
budget before painting. Config data, not tree shape, sets this open-list cost. ADR-0044 decision 2
makes the pass per-capability-push, while ADR-0124's hidden-subtree freeze keeps a closed picker at
zero.

Two cheaper answers are closed. ADR-0132 measured delegate memoization at 19% of the pass; the rest
is resolution, layout and measurement. Text nodes account for 30% of the 125-row figure, including
resolution and layout, while every measurement is a shaping-cache hit. A config cannot window its
own `source`: ADR-0069 decision 2 hides measured extents from Lua, so visible-row data would make
the scroll clamp collapse to the supplied height.

The engine must window it. Items are built in `children_of`, which receives only the property map;
the list's solved viewport is unavailable because taffy has not computed it this pass. The previous
pass has both: `prepare` holds the retained node, children have solved rects, and `scroll` is in the
property map. Read that rect with overscan, accepting one pass of staleness.

This is a structural change, not a filter, and is separate from the four bugs that prompted the
measurement:

1. **Skipping items breaks positional pairing.** `pair_children_by_id_then_position` falls back to
   position, but a window has no stable position. Virtualization would require `key`, which configs
   can be told but cannot receive by default.
2. **A scrolled-out item is not removed.** Unclaimed retained children become `leaving` and animate
   out (ADR-0150). The window must retain them without layout, close to `frozen` but distinct.
3. **The content extent must survive the window.** Twelve children replacing 125 collapses the scroll
   bound from ADR-0069 decision 4. Leading and trailing extent must be restored without affecting
   hit
   testing, duplicate-key checks or `spacing`.
4. **A `geometry` signal on an unbuilt item goes stale.** ADR-0147 publishes solved rects to a config
   handle; a windowed list publishes only its window, which must be documented.

Not built. The real consumer is the wallpaper picker over a large folder, where rows are reached by
scrolling rather than search. The table is the reproducible trigger.

Amendment (ADR-0218): re-measured on this tree, the table above does not reproduce; the cost is
about 22 us a row. The shape and the conclusion stand.

Built by ADR-0374, which answers the four problems above.

## 0192. A pass and a tick owe the screen different things, and one flag cannot say which ran

ADR-0178 narrowed a tween repaint to instances named by `Scene::tick`; ADR-0185 added `stale` for
decode refusals that no tree can ask for. The main loop used `re_resolved` for both meanings: it
starts as "a pass ran" then widens to "a pass ran or a tick advanced something", and narrowing read
the widened value.

A re-resolving turn does not tick. With any `stale` surface, the narrowed arm therefore received an
empty tick list, repainted only the stale surface, and hid the panel, window or rewritten surface
changed by the pass until another repaint reason appeared.

Amendment: every turn with a due frame callback ticks, pass or not. A narrowed pass retargets only
its own instances, so skipping the tick froze every other surface's tween mid-flight.

The meanings now have two names. Pure, tabulated `repaint_for_turn` makes `passed`, `typed` and
`landed` scene-wide; `ticked` and `stale` narrow the set; nothing owed paints nothing. It sits beside
`narrowed_repaint_targets` because the decision needs no `TrackedSurface` and has been wrong twice.

The same flag chose how much protocol state to push. `apply_resolved_surface_state` runs
`apply_resolved_state` over every tracked surface, parsing the role spec and doing a `wl_region`
create/add/set/destroy per surface. `apply_input_region` deliberately does not diff because a GPU
repaint costs more than the round trip. That is true for a pass, not a tick: one panel fading at
60 Hz walked eighteen trees and issued seventeen region round trips per frame for unpainted surfaces.
The narrowed apply takes the instances named by the tick. `Scene::tick` mutates only returned trees,
so unnamed surfaces still match their last pushed tree.

One push item is outside the scene. ADR-0051's popup latch reads `pointer_input_count`; its reopen
serial is armed by a press or release and cleared at that turn's end (ADR-0049 amendment). An
`on_click` that sets already-true `visible` re-resolves nothing, so narrowing could leave the popup
shut. The latch now has its own popup pass whenever a serial is armed and the full apply did not
cover it.

Both halves are pure functions, `repaint_for_turn` and `surface_state_for_turn`, tested over inputs.
ADR-0185's main-loop gate needs a compositor (`wayland/mod.rs`); these decisions do not.

## 0193. A thumbnail is only a thumbnail because of the directory it is in, so the reader has to check

`$XDG_CACHE_HOME/thumbnails/normal/` is shared by every process of the user. Its path contract caps a
file at 128 pixels on its longest edge. `read_valid` checked `Thumb::MTime` and `Thumb::URI`, then
decoded any pixels. That decode was `Charge::Free`, taking no permit from the pool ADR-0187 built, on
the grounds that a thumbnail is bounded by the caller's slot size. Nothing enforced the bound, so a
full-size PNG with matching mtime could decode uncounted up to `MAX_DECODE_EDGE` beside four
charged workers. The `png` reader's header is already open, so checking it is free.

The header check alone is not enough: `read_valid` validates one open, then decodes a second pathname
open that this user-writable directory can change between them. The slot size is therefore passed to
`decode_within_limits` as the decoder's edge limit, using the same mechanism as `MAX_DECODE_EDGE`.
The header check remains as the cheaper early refusal; the decoder limit makes `Charge::Free` safe.

The writer also trusted `.obelisk-{pid}-{mtime_secs}.png.tmp` to be unique. The four workers share a
process, so two sources with the same mtime second chose it. The loser failed `create_new`, then its
cleanup unlinked the winner's file, making both renames fail and forcing full-size re-decodes. A
process-wide counter now names temps, and creation is outside the cleanup closure, so cleanup cannot
reach a file this call did not make. The final md5 name cannot be the temp name because two writers
for one source share it.

A pid is unique only among live processes. A temp orphaned mid-write could block a reused pid, and
nothing above `write` retries. A taken name is therefore retried a few times, costing four `open`
calls in the impossible case but avoiding a cache that needs manual clearing.

## 0194. The thumbnail a decode just wrote is the right source for the texture it is about to make

`decode_raster` scaled the full source twice on first open: to `slot.px` for the freedesktop cache
and to `stored_size` for the texture. Two downscales of a 4096x4096 image took 54.4 ms versus 26.8
ms for one, with the second starting from pixels already reduced to 128 on a side.

Every later open reads the cached PNG and scales it to `stored_size`. Scaling from the thumbnail
makes first and later opens produce the same pixels.

The thumbnail must cover `stored_size` in both axes. `stored_size` fills the box while `thumbnail`
fits inside it: a 16:9 wallpaper in a 128 box becomes 128x72 and stores at 228x128, so reuse would
upscale it. Square-ish sources take the shortcut; wide ones keep full-source scaling.

Amended by ADR-0317: both scales are now bilinear; the 27 ms second pass measured `thumbnail`.

## 0195. `blur` is opt-in per node and the region is derived from where that node is painted, because "what can be clicked" has one right answer and "what should be blurred" does not

`ext-background-effect-v1` has three requests -- `get_background_effect(wl_surface)`,
`set_blur_region(wl_region)`, `destroy` -- and niri implements it. The no-client alternative is a
niri `layer-rule` matching our `obelisk-{id}` namespace.

The rule was measured and rejected. With a full-screen click-catcher and one 620x260 card over a
striped backdrop, luma spread far from the card went from 224 off to 5 on. It blurs the surface
rectangle, and `panel_host`, `modal_host` and the wallpaper are screen-sized, so opening a panel
would blur the desktop. It is right for a bar and wrong elsewhere.

1. **Per node, opt-in, and never inferred.** The first design inferred surface regions from
   `background` alpha under 1. `dev-config` sets `background = "#00000000"` on eight invisible
   controls, while border-only or image-backed glass has no background alpha. A node that wants blur
   says so.
2. **`blur` is a `BOX_PROPERTIES` name, so the four surface roles accept it too.** A root that paints
   its own box can ask, which the earlier surface-level design would have made a second mechanism.
3. **The region is where the node is *painted*, not where `overlay_input_regions` puts it.** That
   walk composes no ancestor transforms (`painted_bounds`) and carries no ancestor clip. This walk
   composes the matrix and intersects the clip, mirroring `layout::paint::build_node`, which clips
   each child to its parent's box. A translated notification must blur where it paints; a history
   card outside a `max_height` list must not blur. The result is exact for these translations;
   rotated
   or scaled nodes contribute their bounding box.
4. **A claiming node does not stop the walk.** The input walk stops at a claimed box because it asks
   whether a point hits something. Blur asks for every painted contribution, so a marked child
   inside
   a marked parent unions. A rounded parent that does not clip can have children painting outside
   its
   corners.
5. **`wl_region` has no radius, so a rounded box is sent as strips.** The middle is one rectangle;
   the corner bands use merged equal-inset rows, about `radius` rectangles rather than one per row.
   A 620x260 card at `radius.md` measured 27 wire rects versus roughly 600 for scanline
   rasterisation.
6. **This one diffs, and `apply_input_region` still does not.** One `wl_region` round trip is cheaper
   than the GPU repaint that follows input changes. With 27 rects per card and unchanged regions on
   every fade frame, blur does not resend an unchanged region: one `set_blur_region` versus four
   `set_input_region` calls over the same startup.
7. **Absent support is silence, not an error.** No manager, or a capability the compositor withdraws,
   means nothing is pushed and the config hears nothing. The capability is tracked live because the
   protocol permits the bit to go away with existing regions.
8. **The effect object is lazy and dies with its `wl_surface`.** Most surfaces never set `blur`.
   `unmap` drops the object and clears the last region; the next map builds and pushes a fresh pair.

- **The object outlived its `wl_surface`.** A tooltip is destroyed and recreated on every hover;
  `drop_popup_object` keeps the `TrackedSurface` and swaps the surface under it, while `unmap`,
  which does drop the effect, returns early for anything that is not a panel. `set_blur_region` on
  the inert object is a protocol error: the compositor killed the client, the renderer panicked,
  and three generations died inside 60s. Store the `wl_surface`'s `ObjectId` beside the effect and
  rebuild the pair before comparing regions, since a same-size reopen would otherwise keep it dead.
- **The clip was intersected in the wrong space.** `layout::paint::build_node` intersects ancestor
  boxes untransformed, then applies one composed canvas matrix. Intersecting transformed boxes drops
  a child that its parent's translate carries back into view.
- **Rounding was applied after clipping.** A half-scrolled card's straight cut was rounded too,
  pulling blur off its visible straight sides. Round the node's box, then cut.
- **A box as small as its own rounding lost everything.** An unconditional middle strip emitted an
  empty rectangle at twice the radius; sampling the corner at each row's outer edge made a 2x2 at
  radius 1 emit nothing. Sample at the row's centre.
- **A changed region needs a commit.** It lands on the next `wl_surface.commit`, while
  `paint_surface` skips draw and commit for an unchanged display list. A lone `blur` flip would stay
  pending; marking the surface `stale` costs one repaint.

Not built: a per-node opt-out. Suppressing a child cannot remove blur its parent requested, which is
hole-punching and a different feature; `dev-config` has no translucent box without blur. Also not
built: blur *parameters*. Strength, passes and xray live in compositor configuration, and the
protocol carries none, so `blur` is a boolean.

Also not built, and both are edge cases with no consumer: a descendant of a `clip = "Rounded"`
parent inherits only the rectangular clip, so a square child inside a pill would blur masked corners;
and regions are not re-derived when the blur capability returns, beyond clearing the record so the next
resolve pushes again.

Verified on the wire against niri: `capabilities(1)`, one `get_background_effect`, one
`set_blur_region`, and 27 `wl_region.add` calls, with the middle band first
(`add(200, 280, 620, 220)`) and corner strips inset symmetrically. The lifetime fault was pinned by
27 tooltip cycles with no protocol error; 14 had killed the previous build.

Amendment (#114): a node whose `opacity` tween touches 0 (a signal fade, `from = 0`, an exit,
keyframes through 0) asks for blur only above half the highest value the run reaches, read by
`Tween::span` from every keyframe and from an eased reversal's logical ends. The protocol has no
strength, so a fade from 0 used to blur at full strength on its first frame. A node at rest, or
running between values above 0, keeps blur at any opacity above 0. Rejected: a fixed 0.5 cut on
effective opacity, which took blur from boxes resting at 0.5 or below. The region diff keeps a fade
to one `set_blur_region` each way. ponytail: a cut-short enter or exit and a spring retarget cut
wherever the new run puts it.

Amendment (#145): a run that cuts short a fade through 0 while the box is under that fade's cut (an
interrupt with another spec or a spring, or an exit) keeps the fade's span (`Tween::carried`), so
its blur still switches at half the old peak. Above the cut, or after a played-out keyframe run, the
new run spans only itself. This replaces the ponytail above. ponytail: a run that stays under the
old cut gets its blur only at rest.

Amendment (#144): Hyprland 0.57.2 blurs a whole popup (`blur_popups`, `decoration:blur:popups`)
whose ext-background-effect region is empty, null or off-surface: it checks only that the raw
region is non-empty (OpenGL.cpp:1936), intersects it with the surface box (1938), and an empty clip
draws all damage (1702-1720). With `HYPRLAND_INSTANCE_SIGNATURE` set and non-empty, a popup whose
glass is hidden sends a 1x1 region at (0,0): one blurred logical pixel, seen live as a speck. niri
draws nothing for an empty region (checked live), so other compositors keep it. A surface whose
tree has a `compositor_blur` node takes its effect object on its first pass, so neither the popup
rule nor a blanket `layerrule blur` blurs it whole before its glass shows; the tree walk runs only
until then, about 5 us per pass in a debug build, inside the noise between base runs. Rejected: an
off-surface 1x1, which brought the whole-popup rectangle back live; a null region or destroying the
effect, which hand the surface back to the rule. ponytail: drop the 1x1 once Hyprland honours an
empty popup region.

## 0196. The name is Obelisk, in the record as well as the code

"Oblisk" was a misspelling of the object this is named after, carried from the first commit through
1,303 occurrences in 200 files. All of them moved together: the Lua namespace is `obelisk.*`, the
binaries are `obelisk` and `obelisk-renderer`, config is `~/.config/obelisk`, the socket is
`$XDG_RUNTIME_DIR/obelisk-shell.sock`, the bus name `org.obelisk.Supervisor`, the environment prefix
`OBELISK_`, and the shader entry points `obelisk_effect`, `obelisk_opacity`, `obelisk_from` and
`obelisk_to`. A three-case replacement was enough and could not overreach, because "oblisk" is not a
substring of any other word: every occurrence in the tree was this project's own name.

Now, because the Lua namespace and the shader uniforms are config-facing contracts with nobody yet on
the other side: nothing is pushed to origin, no machine has an installed copy, and 0.1.0 does not
move, since versioning starts at the first push.

The 195 earlier entries were swept too, against this file's rule that an entry is dated evidence and
is not edited to match what shipped later. That rule protects the substance of a decision, and no
entry here decided how to spell the project; leaving them citing a name that no longer exists would
preserve a typo and cost each reader a moment deciding whether "Oblisk" was something else.

Rejected: keeping "Oblisk" as a stylized name. Nothing chose it.

Rejected: an `oblisk` alias in the Lua namespace, to spare configs that do not exist.

## 0197. `obelisk call` runs a config's own verbs, because a keybind could only write state

`obelisk set`/`toggle` was the only frame a control client had. It reseeds a declared `state` and
marks the scene dirty, and nothing hangs a config callback off that write; rendering may not have
side effects. So a keybind could change what the shell *drew* and never what it *did*, and
`lib/screen_recording.lua`'s `start`/`stop` were reachable from a mouse and nothing else.

`action(name, fn)` declares a verb and `obelisk call <name> [args]` runs it, waits, and prints what
it returned. `name` is one opaque string: `rec.toggle` groups for a reader the way a module path
does, and nothing splits on the dot, so no delimiter rule can surprise a config. Arguments and the
return value cross as JSON, marshalled by `capability::invoke`'s conversion in both directions.

The shape is this codebase's own outbound verb, `obelisk.<cap>:invoke(action, ...)`, not the QML
predecessor's `IpcHandler`. `CommandParams` itself is not reused: its `generation_id` and
`expected_revision` describe the Renderer's view of a capability, and an external caller has neither.
A target is a namespace in the key and nothing more -- no `rec` object is created, because config
exports are not the Supervisor's capability roster.

Four frame variants and two payloads. The Supervisor assigns the id, never the client: every control
peer is `CONTROL_CLIENT_GENERATION`, so the id is the only thing that tells two waiting callers
apart, and believing a client's own would let one collect another's answer. It records which
generation was asked and refuses an answer from any other, which a swap mid-call can otherwise
produce. Pending calls are capped and dropped with their connection.

Registrations last one evaluation, cleared beside `on_change` handlers (ADR-0115) and for the same
reason: they are closures over locals that the next evaluation replaces. A failed evaluation leaves
them cleared rather than half-registered.

Returning nothing and returning `nil` are one answer, because Lua cannot tell them apart. A raise or
an unmarshallable return is a failure and the caller's non-zero exit; a returned `{ error = ... }`
table is a table, or the two could never be distinguished. A handler runs under the same CPU budget
as an `on_change` handler.

Rejected: a callback on external `state` writes. Two files instead of eight, but its only use is
side effects, and a side effect asked for from outside is a call -- a second way to do this, kept
forever once configs adopted it.

Rejected: a `state` holding a token a keybind flips to mean "do it". A command protocol inside a
signal whose value means nothing, and scripts would come to depend on the flip.

Rejected: a fifo read by a long-lived `process.run`, which worked already. A second control channel
beside the socket built for this, untyped, with a shell loop reaped and respawned on every save.

Not built: any boundary beyond the socket's. `$XDG_RUNTIME_DIR` is `0700`, so a caller is already
this user, and a process of this user can run what it likes without asking the shell. An action is
reachable by anything that can reach the socket, which is what `set`/`toggle` already were.

What a synchronous answer can say is bounded: `rec.toggle` returns `starting` or `cancelled`, naming
what the press did, not whether a capture later succeeded. It is read before the `slurp` exit
callback runs, so the state itself would report `starting` for a press that just cancelled.

An answer is capped well under the 16MiB frame limit. A frame that cannot be written is a dead
socket to the writer, so an oversized return would cost the Renderer's whole connection rather than
its own call.

Known, and not fixed: a config reload while a region selection is open loses the `slurp` handle,
because an in-place reload re-requires the module. The cancel survives, so the capture the user
cancelled cannot start; the overlay stays up until Escape, and `starting` clears when its callback
finally runs. Holding the handle somewhere an evaluation cannot reset means storing a userdata
outside `state`, which is machinery for a window that needs a config save mid-selection to open.

Verified against a live niri session: `obelisk call no.such.thing` exits 1 naming it, a first
`rec.toggle` prints `starting` with `slurp` on screen, and a second prints `cancelled` with the
child gone, repeatably in both directions.

## 0198. The instruction hook is installed for the life of the VM, not around each budget

Installing a Lua hook does not retrofit coroutines that already exist: a new thread inherits its
creator's hook, and a creator running while nothing was budgeted has none to pass on. `shell.lua`'s
own top level is exactly that moment, so

    spin = coroutine.wrap(function() while true do end end)

stored there and resumed from any getter ran with nothing to stop it. Reproduced: the call never
returned. That is the render thread, so it is Wayland. `StdLib::COROUTINE` is granted to configs.

The refcount that decided when to remove the hook is what opened those windows, so it is gone and
`install_hook` runs once in `signal::register`, before any config code. `HookHolders`,
`acquire_hook` and `release_hook` go with it, and `CpuBudget`/`LayoutPassBudget` now only push and
pop deadlines. This reverses the "install on 0->1, remove on 1->0" half of ADR-0022 decision 2,
which was right about reentrancy and wrong about coverage.

The cost is the callback every 1000 instructions with no budget live, where `expired_budget` finds
no deadline stack and returns on its first lookup.

Not fixed, and now precise: a config that catches the hook's error and keeps spinning still has no
bound, because the gates are cooperative. `obelisk call` (ADR-0197) made that reachable from any
process of this user rather than only from a click, which is what prompted looking.

## 0199. A shell with no terminal writes its log to a file, because the compositor that started it kept nothing

`spawn-at-startup "obelisk"` gives the shell `/dev/null` for stdout and stderr, so a session's
diagnostics were gone before anyone could ask for them. Checked on the running shell: both
`/proc/<pid>/fd/1` and `fd/2` pointed there. A service unit would have handed them to the journal,
but the shell is started from the compositor's config on purpose (`justfile`'s `install` recipe
says so).

Every diagnostic in both binaries is an `eprintln!`. So `log::capture` is two `dup2` calls onto
`$XDG_RUNTIME_DIR/obelisk-shell.log` rather than a logging crate, a level filter or a second
format: the Renderer inherits the descriptors through `spawn_group_leader`, and a panic message
lands in the file because nothing of ours sits between the process and the write. `obelisk log`
prints the file and `-f` follows it, after `quickshell log -f`.

Three things the shape settles:

- **Only `/dev/null` is taken over, per descriptor.** `capture` reads `/proc/self/fd/1` and `fd/2`
  and replaces only the ones naming it. Two earlier versions were wrong: an `is_terminal` test
  swallowed a redirect and a pipe, and testing stderr alone while replacing both left
  `obelisk >mine.log 2>/dev/null` writing an empty `mine.log`. Teeing rather than replacing needs a
  pump thread, and that thread dies with an aborting process still holding the panic message it was
  about to write.
- **Truncated per run, and no rotation.** Per-login state beside the control socket; the run worth
  reading is the current one. `ponytail:` a runaway `eprintln!` loop fills `$XDG_RUNTIME_DIR`, and
  the ceiling is sharper than a large file. `eprintln!` panics when the write fails and release is
  `panic = "abort"`, so the shell dies and everything else on that tmpfs loses the space. Taken
  anyway: bounding it needs a size check in the write path, and the only shapes that survive an
  aborting producer are the rejected pump thread or a separate collector process. That is a second
  process to bound a loop that is already a bug. It is a new failure though, not a worsened one:
  the same loop used to write to `/dev/null` for free.
- **An OFD lock says who is writing.** `--follow` stops when the writer's lock frees, and a crash
  frees it as readily as an exit. `F_OFD_SETLK`/`F_OFD_GETLK` rather than `flock` for the one
  property `flock` lacks: the reader can ask without taking. A probe that locks what it tests is
  itself a writer while it holds it, and a shell starting inside a reader's 200ms poll would find
  the log owned and spend its whole run on `/dev/null`. The same lock stops a second shell blanking
  a running one's log, which is why the open does not truncate and `set_len(0)` follows the lock.
  It frees when the last descriptor on that description closes, Renderer copies included, so a
  lingering child keeps a follow alive.

quickshell keeps a second, structured `log.qslog` beside the plain one so `-r` can re-filter a
finished run at read time. Not copied: there are no log levels here to filter by.

Amendment (2026-09-15): both binaries replace std's `eprintln!`/`eprint!` with `shared`'s, which drop
a failed write. A full tmpfs no longer aborts the shell; only a dependency's own write still can.

Amended by ADR-0222: no log lock or truncation; one log per instance directory.

Amended by ADR-0229: there are levels now, and every line carries a clock and a subsystem.

## 0200. The active route index is re-read from `info`, because PipeWire never pushes one that appears late

`obelisk` starts from `spawn-at-startup`, before the ALSA card has settled. `bind_device` bound
device 43 and called `subscribe_params(&[Route])` while the card still had no `Route`, and PipeWire
answered with nothing. The profile landing a moment later emits `info` with `PARAMS` changed and no
`param` event, so `device_routes` stayed empty for the session and `write_device_route` dropped
every hardware `set_volume`. Clicking the volume widget did nothing, bar and audio panel alike, on
every login since the feature landed.

Found in the log ADR-0199 added, on the first boot that had one:

    audio: sink 50 routes through device 43 port 7, whose active Route index has not been seen

Reproduced without rebooting, which is also the check:

    pactl set-card-profile 43 off      # no routes exist
    <start the shell>                  # binds, subscribes to nothing
    pactl set-card-profile 43 output:analog-stereo+input:analog-stereo

So `Route` is enumerated from the device's own `info` handler on every `PARAMS` change and
`subscribe_params` is gone. A bind always answers with one `info`, so startup still enumerates
once, and later ones cover what a subscription would not: a profile switch, a plugged headset, a
card that settles after login. The proxy is an `Rc` for that handler to reach, held `Weak` there
because a strong one is a cycle through the listener the device owns.

No unit test: the behaviour is the daemon's, and tests here do not touch a shared daemon. The recipe
above is the check; `extract_route_target` already covers the parsing half.

`bind_device_node` subscribes to `Props` the same way and is left alone, because a node is created
with its `Props`. If a sink ever reads zero volume at login, suspect this first.

## 0201. `fuzzy` is fzf's scorer in the engine, with the finder left in config

1. One global, `fuzzy(haystack, needle) -> score?, start?`. Not a capability: it is read inside
`computed`s, which must be pure and synchronous (ADR-0021).

2. The scorer only. `createFinder`, `find` and `sortResults` are iterate/sort/tiebreak/cap, which
`launcher.lua`'s `filter` already was. `start` is returned because the mirror tiebreaks on it; match
positions for highlighting are not, because the mirror computes none either.

3. Ported from the mirror's `Services/Utils/Fzf.qml` -- BSD-3-Clause, copyright 2021 Ajit -- with
every constant unchanged, rather than taking a matcher crate. `LauncherService.route` decides the
web row on `maxAppScore < Math.max(32, q.length * 25)`; a different score scale turns that copied
threshold into a number to re-tune by feel.

4. Rust rather than config Lua: O(needle x haystack) per candidate on every keystroke is ~30k inner
steps over 300 entries, 1-3ms interpreted against tens of microseconds compiled, out of 5ms.

5. Non-ASCII keeps the mirror's separate greedy scorer, ceiling and all. Its numbers do not line up
with the DP's, so a list mixing alphabets orders the two groups by slightly different rules.

Rejected: porting the 350-line JS into `dev-config`, which spends the graph budget to own more code
than the engine version. Also rejected: keeping the five hand-rolled tiers, which agreed with fzf
everywhere except initials -- "vsc" scored "Visual Studio Code" in the same bucket as every other
name holding v, s and c in order, then preferred the shortest.

## 0202. `obelisk.system.monotonic` is published beside `time`, because a countdown was reading a clock the user can move

1. Publish monotonic seconds beside `time`, from an `Instant` taken when the `system` capability is
   first started. The epoch is arbitrary; only a difference is defined. Sample the elapsed clock each
   tick rather than counting ticks, and gate the push on the whole state rather than the wall second:
   gating on `time` stalls `monotonic` for as long as a repeating clock correction resamples one
   second, and a countdown armed from a stalled reading fires the moment it unsticks.
2. Use it for idle timing, the power countdown, and the media position's elapsed term.
3. Keep wall time for persisted timestamps and capability-owned stamps. Weather freshness, the
   updates "last checked" line and notification times are anchored to stamps that outlive the
   session, and monotonic would break them at the first restart.
4. Exclude suspend with `CLOCK_MONOTONIC`; expose `CLOCK_BOOTTIME` separately if anything needs it.

Amendment: the retry deadlines and the recording clock moved too. Weather and currency each hold
two deadlines in one handler, a session-owned retry and a freshness check against a stamp on disk, so
those now read `monotonic` and `time` respectively rather than sharing one. Recording stamps its own
start instead of reading `recorder.started_at`, because every term in its elapsed calculation is a
duration and a capability's stamp could not join them: a monotonic reading only compares against
another from the same origin, and each capability would own a different one.

Still on wall time: the update panel's "took N min" line. Its end is `install_finished_at`, the
capability's stamp, so moving it would mean config observing the end and stamping it again -- another
state and an edge detector for a line that is wrong only if the clock is set mid-install.

Deferred: a timer API owning every deadline. Displayed elapsed durations still need a clock to
subtract.

## 0203. `timer(ms, fn)` is a list of its own, because a callback cannot be scheduled the way `delay` is

1. One-shot only, returning a handle with `cancel()`. A repeating flavour would have to choose
   between fixed-delay and fixed-rate and then answer what a missed deadline means; only the config
   knows, and re-arming expresses either.
2. Its own sorted list, not the `WakeDeadline` slot `delay`/`pulse` share. That slot works because
   those are pull-based: a due wake dirties the scene and the pass re-reads every clock signal it
   reaches, so nothing needs identity. A callback has to run whether or not any node reads anything,
   and ADR-0124 never resolves a hidden subtree, so a pull-based timer behind one would never fire.
3. Cancelling stays effective inside a due batch, including a timer cancelling itself. Taking every
   callback up front, as `notify_change` takes its handler list, would run one the previous callback
   had just cancelled. The batch is drained out of the armed list in one move and each callback
   taken from it by index, so dispatch is linear rather than a search-and-shift per timer.
4. A timer armed by a callback waits for a later turn.
5. Dispatch precedes the turn's re-resolve. It resolves the applied tree, so a reload still waiting
   on `ApplyPendingReload` paints its new bindings when that lands, not from here.
6. Cleared with `action`'s registrations, before an evaluation and after a failed one (ADR-0115): a
   callback held past a reload closes over the previous evaluation's locals. Ids keep counting across
   a clear, so a handle from before it cancels nothing armed after it.
7. `[1, 86400000]` ms, not `delay`/`pulse`'s 60-second ceiling, which could not express
   `lib/idle.lua`'s two-hour suspend stage.

8. A registration is staged until its evaluation's output is applied, then promoted; discarded if
   that output is refused or superseded. Without it a topology change leaves the outgoing process
   running the incoming config's timers beside the candidate's, and both fire. Timers alone get this
   and `action`/`on_change` keep ADR-0115's overlap, because only a timer fires without an external
   trigger: an action waits for `obelisk call`, and a handler waits for a push both generations get
   anyway. Deadlines are absolute, so staging costs a promoted timer no accuracy, and a callback
   arming a timer is not an evaluation, so it goes live at once.

Accepted: the budget is per callback, as `action` and `on_change` are, so a batch spends one per
timer.

Rejected: a heap with cancellation bookkeeping; the expected workload does not justify it.

Amendment, ADR-0444: nothing is staged beside the live timers any more. The old ones are set aside before the
evaluation, replaced when it applies and put back when it fails.

## 0204. A `Background` surface claims input only where a handler sits, because paint stands in for occlusion and nothing is behind the bottom layer

ADR-0038 decision 5 derives a surface's input region from what it draws: a visible node claims its
box when it paints, or when it is a `button` carrying a pointer handler. ADR-0195 restated the reason
as "what can be clicked has one right answer and so needs no config input". The wallpaper is the
counterexample.

`modules/global/wallpaper.lua` paints an opaque ground and a full-surface `image`, and carries no
handler and no `hover`, so the walk handed the compositor `0,0 3440x1440`. Measured on Hyprland
0.56.2: toggling a special workspace off over an empty workspace left the hidden scratchpad's window
focused, so the bar's active-window widget kept naming it and `killactive` still killed it.
`CInputManager::mouseMoveUnified` walks Overlay, Top, windows, then Bottom and Background; with no
window on the workspace it reached the wallpaper, and a found surface that is not keyboard-focusable
is no reason to clear window focus -- `refocusLastWindow` re-asserts the last window outright.
Twenty toggles: stale focus every time with the shell up, none with it stopped, none with the
wallpaper's region emptied.

Paint is not an aesthetic here, it is a stand-in for occlusion: a drawn card must not leak a click to
the window behind it. Nothing is behind `Background`, so there the stand-in claims a whole output for
a surface that cannot use it, and takes the desktop's focus-through with it.

1. **The carve-out is by layer, not by surface and not by config.** `Background` drops the paint half
   of the solid test and keeps the handler half. Every other layer is unchanged, `Bottom` included,
   which has something under it.
2. **A role with no `layer` keeps the proxy.** A window, popup or lock parses no layer, so the walk
   reads `parse_layer` and treats anything but `Ok(Background)` as occluding.
3. **A clickable wallpaper stays expressible.** A `button` with `on_click` claims its box on
   `Background` exactly as it does anywhere else.

Amended by ADR-0295: any node with a pointer handler claims its box; `button` is removed.

Rejected: dropping the paint proxy on every layer, so that only interactivity ever claims. It is the
more uniform rule, and removing the paint/input coupling is the better long-term model, but as
written it is wrong twice over. `hover` is not a pointer handler, and `dev-config`'s battery,
bluetooth, network, updates, screen-recorder, idle-inhibitor, launcher and wallpaper indicators are
`rect`s carrying `hover` and no `on_click`: they receive pointer events today only because they
paint, so the rule would silently retire eight tooltips. Counting `hover` as interactivity repairs
that and does fix the wallpaper, which leaves one real trade -- the engine would stop guaranteeing
that a drawn overlay is opaque to input, and a future painted surface with neither handler nor hover
would leak clicks and focus-follows-mouse focus to whatever sits behind it. That failure is silent
and lands a stray click in another window, which is the shape of bug this ADR exists because of. Do
it as its own change with a one-time audit of every painted surface, not folded into a focus fix;
`tooltip` and `osd` are the two surfaces it would newly make click-through.

Rejected: a surface property such as `input = "None"`. The wallpaper would be its only writer, and it
moves a fact the engine can derive into something every future inert surface has to remember.

## 0205. Hyprland's `main` keyboard is the one being typed on, which closes ADR-0034.2's cycling gap

ADR-0034.2 decision 4 recorded that Hyprland "lacks reliable name-to-code correlation" and left
`active_layout_index` pinned to `0`, a read-back nothing could cycle from. Both halves are stale
against 0.56.2, verified live rather than from docs:

1. `j/devices`'s `keyboards` entries carry `active_layout_index`. Read it; no name-to-code table is
   needed. It stays `#[serde(default)]` so an older Hyprland reports the previous `0`.
2. The `main` field serializes `IKeyboard::m_active`, which `CInputManager::onKeyboardKey`
   reassigns on every key event. ADR-0034.2 decision 3's "select one keyboard" mechanism stands;
   what it got wrong is that the one keyboard is fixed. It tracks whoever typed last, which is why
   a physical `grp:alt_shift_toggle` moves exactly that device and the read follows it.
3. `switchxkblayout` accepts `main` as a device target, resolved against the same `m_active`. Aim at
   the word, not a tracked device name; a click before the first read is no longer dropped.
4. Read `j/devices` over `.socket.sock` rather than spawning `hyprctl`, per ADR-0118 decision 2, and
   read the write's reply. An out-of-range index answers `layout idx out of range of N` and was
   silent. `hyprland_request` and `hyprland_command` join `hyprland_socket_path` in `compositor`
   (ADR-0118 decision 5).
5. Signal the initial read, and take it whether or not the event socket connects. It applied
   silently before, so `layout_count` stayed `0` in the first snapshot and an indicator drawn only
   for two or more layouts stayed hidden until the first switch.

The resync blocks on the reader thread, so the ticket sequence that ordered concurrently spawned
`hyprctl` calls is deleted rather than ported. That thread also owns the connect: it blocks, and an
`async fn` on a two-worker runtime builds this.

Rejected: targeting `switchxkblayout all`. Layout is per-device, and with `main` tracking the active
keyboard there is nothing to reconcile; `all` would yank layout on keyboards the user did not touch.

Rejected: following the device named in `activelayout>>DEVICE,KEYMAP` instead of `main`. Measured on
an eight-keyboard session, every physical toggle named the `main` device, so the two agree and the
event payload buys only a second source of truth.

Known limitation: `m_active` moves for any keyboard-class device, and that session's eight include
media, system-control and power-button nodes. A key on one of those makes it `main`, so both the read
and the write follow a device nothing is typed on until the next real keystroke moves it back.
Narrowing the set means guessing which nodes type, against Hyprland's own answer. Left alone until a
session reports a wrong layout.

## 0206. Session verbs branch in config, and only the two the compositor owns

`power_menu` ran `niri msg action quit` and the idle stage ran `power-on/off-monitors`, so on
Hyprland logout and the whole blank stage did nothing.

1. Branch in Lua, in `lib/compositor.lua`, on `workspaces.compositor`. ADR-0119 decision 3 publishes
   that name so config can choose policy, and ADR-0056 decision 1 refused a compositor trait in the
   Supervisor. A session verb is not a capability, so neither grows for this.
2. Only `logout` and display power branch. Reboot, poweroff and suspend are logind's and identical
   under both compositors; giving them entries would imply a difference that does not exist.
3. Hyprland's spellings are `hl.dsp.exit()` and `hl.dsp.dpms({ action = "on"|"off" })`. 0.56 parses
   the command socket as Lua, so the pre-0.56 `dispatch exit` dies in that parser. `dpms` toggles
   when passed no table, so the field is always explicit.
4. `detach` returns whether anything ran, and the caller may not record the verb as done on `false`.
   `idle.blanked` is the `dpms` stage's `done` predicate. Setting it on a no-op arms lock and then
   suspend over a lit screen, and `set_displays_powered`'s equality guard then refuses every retry.
   Found in review, not in use.

ADR-0118 decision 2's "command sockets, not subprocesses" binds the Supervisor, which holds the
socket path and a connection budget. Config has neither and already shells out for `systemctl`, so
`hyprctl` and `niri` here are subprocesses on purpose.

Rejected: a `session` capability wrapping these in the Supervisor. It moves one compositor check
from Lua to Rust and costs a second place that decides compositor identity, plus a capability whose
whole job is running two commands.

Amendment, ADR-0435: display power is `mantle.outputs:power` and `power_all`. Logout stays in config.

## 0207. A Renderer file splits by concern when its tests can move with the code

ADR-0076's follow-up kept Renderer files whole. `wayland/input.rs` then held 1,557 production and
913 test lines for two jobs that share only `App`: pointer hit-testing, clicks, drags, wheel, hover
and cursor, and keyboard focus with the `secure_submit` buffer.

1. Split a file into a folder of concern files when its tests already call those concerns
   separately, so every test lands beside the code it covers (AGENTS.md: tests live beside the
   code). `wayland/input.rs` becomes `input/mod.rs` for the seat, `pointer.rs` and `keyboard.rs`.
2. Split commits move code only, plus imports and the visibility the extra depth forces. An item
   that was `pub(super)` one level up becomes `pub(in crate::wayland)`, keeping the reach it had.
3. The pass in `layout/scene.rs` stays one file: 160 of its 164 tests reach it through `apply_at`,
   the whole prepare, solve and finish pass. The region scan moved to `layout/region.rs` because
   its 13 tests call it directly and moved with it.

Rejected: splitting by size alone. A file whose tests drive only the whole pipeline gains file names
and loses the one place its tests and its code meet.

## 0208. No Rust test or comment depends on `dev-config`, because the crates are the framework and `dev-config` is one shell built on it

ADR-0155 removed six component tests but kept a `require` test and the Renderer still carried six
tests that loaded `dev-config/obelisk` and asserted its surface list, bar zones, history card and
lock screen. A restyle of that shell failed the engine's build.

1. Engine tests use inline fixtures. The seven loading tests are deleted: `check.rs` and
   `lua/mod.rs` already cover nested `require` with tempdir fixtures, `layout/paint.rs` covers the
   mask glyphs, and `layout/scene.rs` covers the taffy margin workaround.
2. Comments state engine reasons. A config module, theme token or surface id from `dev-config` is
   not a rationale for engine behaviour.

Rejected: keeping the loads as smoke tests. `just check` already type-checks `dev-config` against
`lua-meta`, and whether that shell's layout fits belongs to running it.

## 0209. A debug build boots `dev-config` over every configured directory but `-c`

Debug order: `-c`, `dev-config/obelisk`, `$OBELISK_CONFIG_DIR`, `$XDG_CONFIG_HOME/obelisk`, then
`$HOME/.config/obelisk`; release drops `dev-config`. `-c` sets its own `OBELISK_CONFIG_ARG`, since
sharing `$OBELISK_CONFIG_DIR` could not tell it from the session's variable. This is ADR-0208's one
exception, and release builds never see the path.

Superseded by ADR-0220.

## 0210. A missing lua-language-server fails the gate instead of skipping it

`just types` and `tools/luafmt.py` exit non-zero with an install hint when no lua-language-server is
on PATH or in Zed's extensions, as `lua` already does without `luac`. A printed skip exited 0, so
`just check` and the pre-commit hook passed having checked no stub.

Reject keeping the skip for want of CI: with no CI, `just check` is the only gate.

## 0211. Paint draws cosmic-text's glyphs, and text alignment follows each line's reading direction

`text::atlas::TextPainter` draws the glyphs cosmic-text placed, through femtovg 0.27's public
`fill_glyph_run`, instead of handing femtovg the string to shape again with `fill_text`. femtovg
still rasterizes and packs its own atlas.

Two shapers disagreed on Arabic notifications. femtovg re-derived each drawn line's direction from
its first strong letter, dropped a letter from CaskaydiaCove words whose final letter is two glyphs
in one cluster (`خامس` drew as `امس`), and put a space on the wrong side of a direction change.
cosmic-text's layout of the same strings was correct.

1. `ShapeResult` carries a `ShapedLine` per line: its direction, baseline and glyphs, each naming
   the `fontdb::ID` it was shaped in. femtovg registers every face in the database under that id,
   mapping no new file; a face it refuses draws nothing. The painter's per-variant and
   per-named-family chains (ADR-0104, ADR-0144) are deleted.
2. Paint and `hit::link_under` shape each line alone through `ShapingHandle::shape_lines`. Lines
   end where cosmic-text's `LineIter` ends them (`\r` and `\n\r` too), so paint draws the rows
   measured.
3. `Start` and `End` follow the line's reading direction, as CSS `start`/`end` and Qt's unset
   alignment do: a right-to-left line starts at the right. `Center` is unchanged.
4. A wrapped line shaped alone can disagree with its paragraph's direction. `wrapped_to_fit`
   prefixes U+200F or U+200E when it does; cosmic-text gives the mark no advance.
5. Only paint and link hit-testing keep glyphs (`ShapingHandle::shape_glyphs`), so measurements and
   elide probes do not fill the shaping memo with them.
6. A glyph carries the weight cosmic-text shaped it at, and paint hands `fill_glyph_run` the face's
   normalized `wght` coordinates for it: a variable family's bold is one face at `wght` 700, and
   with no coordinates it drew regular outlines at bold advances.

The baseline is cosmic-text's, centred in the 1.2x line, where it was
femtovg's ascender from the box top, so text moves by half the leading, and a row holding a taller
fallback glyph moves its own baseline.

Rejected: a per-script font key in `fonts {}`. CaskaydiaCove covers Arabic, so Arabic draws in it,
as it does in Quickshell under the same family.

Rejected: carrying glyphs from `Scene::apply` in `PaintStyle::Text`. A `textfield`'s content is
built at display-list time, where the shaping worker is out of reach.

## 0212. NetworkManager proxies are hand-written

`capabilities/network/proxies.rs` declares only the NetworkManager members `obelisk.network` calls,
and the enum values it matches as `u32` constants from `nm-dbus-interface.h`.
`rusty_network_manager` is removed, reversing ADR-0029 item 2.

1. The crate depended on `zbus` with default features, and cargo unions features, so the Supervisor
   carried zbus's async-io executor, `blocking` pool and `async-process` beside tokio. Without it,
   the Supervisor's `default-features = false` holds: 137 crates to 120.
2. Its build script ran bindgen over a vendored `nm-dbus-interface.h`, and `num_enum` derived
   conversions for enums whose every use here matched a few values.
3. BlueZ, UPower, logind, MPRIS and StatusNotifier proxies were already hand-written (ADR-0030).
   The crate's `Connection.Active` proxy subscribed to `state_changed`, a member NetworkManager
   never emits, so that one was hand-written too.

`Connection.Active` stays in `connect.rs`. zbus names signal types after the D-Bus member, and its
`StateChanged` would redefine `Device`'s in `proxies.rs`.

Device tracking is unchanged: `DeviceAdded` and `DeviceRemoved` drive `refresh_devices`, which never
lived in the crate.

## 0213. Every role object dies through one teardown

Amends ADR-0088 decision 1 and ADR-0195's blur-effect lifetime.

1. `App::drop_role_object` is the only path that destroys a panel, window, popup or lock object: blur
   release, child popups, EGL, role object, per-entry resets, then keyboard and pointer scrubs.
2. Roles keep only their own policy: the popup latch, lock-release ordering (ADR-0042), entry removal
   on output loss.
3. The blur effect's surface-id guard is deleted. Every `wl_surface` destroy now takes the effect with
   it, so an effect cannot name a dead surface.

Five per-role teardowns shared 1 of 10 steps. Hidden windows and popups kept `pointer_at` and hover
signals, and pinned their last images against ADR-0182.

## 0214. A button's default cursor and its input region ask one question

Amends ADR-0107 decision 2 and ADR-0109 decision 3.

1. `ResolvedNode::takes_pointer` is true for a `button` with `submit = true` or a callable `on_click`,
   `on_drag` or `on_wheel`. The input region and the default cursor both read it.
2. Drag- and wheel-only buttons show `pointer`. A config wanting `grab` sets `cursor`.
3. Press dispatch keeps its per-gesture checks: each needs its own handler, and a drag-only button
   inside a clickable one must not block the outer click.

A transparent `submit` button claimed only its painted label, so 3800 of its 4800 px² passed clicks
to the window behind, under an arrow cursor.

Amended by ADR-0295: `takes_pointer` asks the same question of every node kind.

## 0215. A command decodes into a typed action variant

Amends ADR-0037 and ADR-0052 decision 1.

1. `parse_action` reads `(action, arguments)` as an externally tagged enum: the action names the
   variant, the arguments fill its fields by position. The wire is unchanged.
2. Checks beyond a type stay in serde: `non_empty`, `lua_list` (mlua sends an empty table as `{}`),
   absolute paths.
3. The stub generator writes one typed `invoke` overload per variant.

38 hand parsers coerced silently 3 times (0eec577). Rejected: named-argument tables, an IDL change.

## 0216. A topology edit rebuilds the changed surfaces in place, not in a new generation

Supersedes ADR-0001's swap path, ADR-0025, ADR-0038 decision 2's swap trigger and ADR-0042's queue of
topology edits until unlock.

1. **Every successful evaluation reports `Unchanged`.** The Wayland loop takes each
   `ApplyPendingReload`: it expands instances from the pending specs, applies the scene against
   them, then destroys removed surfaces and creates added ones. A declaration whose fingerprint
   changed keeps its instance ids and is rebuilt.
2. **Protocol objects change only after the scene apply succeeds.** A failed apply restores the
   previous instances and leaves every surface as it was.
3. **It applies while locked, except an edit that recreates a lock surface.** `lock_stays_authenticatable`
   vets the apply as it vets any reload. Renaming the lock declaration recreates its surface, and
   niri answered that with `duplicate_output` on an output it still counted as locked, killing the
   connection under the held lock (measured live). That apply is refused with its timers; saving
   again after unlock applies it. ponytail: editing the lock while locked needs ssh or a script, so
   nothing re-applies it on unlock.
4. **What changes for the user:** named state, timers and `process.run` children survive a topology
   edit. A rebuilt surface shows a gap until its first configure, which the swap's presentation
   barrier avoided; only the changed surfaces pay it.

ADR-0001 chose a process boundary because Rust could not safely reconcile live native handles. Since
then every role is created and destroyed at runtime (ADR-0049, ADR-0088) through one teardown
(ADR-0213), so a topology edit is the monitor-hotplug path with a different instance set. The swap
had cost two process handshakes per edit and the bugs of ADR-0156 and ADR-0158.

Amendment (2026-09-15): the Supervisor's swap orchestration (`reload.rs`, `reload_link.rs`, the
unlock deferral), the five handshake frames, `ReevaluateReport::TopologyChanged` and the Renderer's
Candidate path are deleted, superseding ADR-0019, ADR-0025 and ADR-0156. The reload round trip goes
too (ADR-0024): it let the Supervisor choose a swap, so `ReevaluateReport`, `ApplyPendingReload`,
`RequestReload` and the reload sequence are deleted, and the Renderer evaluates and applies a
`Reevaluate` in one turn. An edit superseded mid-flight now applies once before the next replaces it.

## 0217. A rounded clip's offscreen target comes from a pool

`draw_clipped` masks a rounded subtree through an offscreen image, and created and deleted that image
every repaint. Measured on `bar@DP-1`, 3440x42, 620 commands, NVIDIA 615.71.09:

| | per repaint | idle CPU |
|---|---|---|
| created per repaint | 8.6 ms | 1.69% of a core |
| pooled | 0.51 ms | 0.89% |
| offscreens skipped entirely | 0.43 ms | -- |

Not the allocation: `create_image_empty` is 20 us and `delete_image` 0.6 ms, 8% between them. The
driver's work lands in `flush`, which is why timing those two calls does not find it. Mesa draws the
same list in 2.5 ms on the same GPU.

1. **The pool hangs off `TextPainter`**, because the ids belong to its canvas and have to die with it.
2. **Keyed by exact size, capped at 16, evicting the size asked for longest ago.** A clip tweening its
   width asks for a new size every frame and reuses none, so uncapped it holds one target per pixel of
   travel.
3. **The caller clears what it takes**, which `draw_clipped` already did.

Rejected: skipping the offscreen when the subtree clears the corners. Both the inset test and the
four-corner-square test matched zero clips of every one built on `dev-config` -- children fill their
rounded parents, so the mask is real work.

ponytail: exact-size matching leaves a tweening clip paying the old cost. Upgrade path is a size class
and a sub-rect composite, handling `FLIP_Y` about the target's height rather than the clip's.
Superseded by ADR-0370.

## 0218. The property map hashes with FxHash, and a resolve moves the values it was copying

`list_pass_cost`'s 125-row fixture, temporary `Instant` guards over a 3.41 ms pass: 28%
`deserialize_lua_table`, 14% taffy `solve`, 11% the `itemfn` call, 8% `LayoutStyle::parse`, 6%
`resolve_properties`. Heaptrack counted 28,300 allocations in it, 40% on three lines.

1. **`PropMap` is `FxHashMap<String, Value>`.** Thirty lookups a node against literal keys of a few
   bytes, where SipHash's setup costs more than the comparison. Those keys are the config's own, and
   a config is trusted code ADR-0021 already bounds with a CPU budget, so collision resistance was
   defending nothing. `accepts` narrows them to the static per-kind lists for every supported kind,
   but admits any key on a kind with no `NODE_PROPERTIES` row, whose map is built before
   `ensure_supported_kind` refuses it (closed by ADR-0219). Maps a config keys by *data* -- `Scene::surfaces`,
   `seen_keys`, `retained_by_id`, `parse_animate`'s -- keep SipHash. `rustc-hash` was already in the
   tree through cosmic-text and mlua.
2. **`resolve_properties` takes the raw map by value.** It copied a map it then dropped: a fresh
   `String` per key, and for a string or table `Value`, the `Rc` its first clone allocates. A
   surface root still clones, being resolved once per output.
3. **Five smaller ones.** `str::to_owned` over `BorrowedStr::to_string`, which formats into a
   growing `String`; a duplicate-key `contains` before the `insert` that copied the key; `&element`
   for `itemfn`, whose value is rooted anyway for the `key` call after it; `with_capacity` on the
   ids a `Result` collect cannot size; and skipping the leaving/staying `partition` when nothing is
   leaving.

| rows | 12 | 50 | 125 | 500 | allocations |
|---|---|---|---|---|---|
| before | 0.32 ms | 1.33 ms | 3.41 ms | 14.2 ms | 28,300 |
| after | 0.28 ms | 1.14 ms | 2.81 ms | 11.8 ms | 24,700 |

18% off the pass, 27 to 22 us a row. Both rows are this tree; ADR-0191's 32 us was an older one, and
its virtualization is still what a large folder needs. `read_seam_cost` stays in its 130-156 ns range.

Rejected: `accepts`'s linear scans, 10 ns a call (ADR-0219 hoists them anyway, as a side effect of
keying by the matched name). And `&element` for `key`, which unlike `itemfn`
moved rather than cloned, so borrowing roots the item for the rest of the loop -- visible to a `key`
collecting garbage behind a weak table.

ponytail: `deserialize_lua_table` is still the largest phase, half of it a `String` key allocated per
property per node per pass. The upgrade is `&'static str` keys from the lists `accepts` matches
against; `PropMap` is an alias, so the cost is canonicalising every insert and the unknown-kind hole
above, not the signatures.

Amendment (ADR-0219): built. `accepts` is gone; the match returns the static, and decision 1's
accept-everything arm for an unrecognised kind is a refusal.

Amendment (2026-10-07): the 10 ns was the first row's price. A scan of the ~130 property rows cost
3.4 ns for the first row and 116 ns for the last; `rows_named` indexes them by name, 2.9% fewer
instructions on the headless bench.

## 0219. A property key is the vocabulary's own `&'static str`, not a copy of what the config wrote

ADR-0218's `ponytail:`, built. A `String` per property per node per pass went into
`deserialize_lua_table`: allocated from the Lua key, compared against the accepted-property lists,
then kept for the life of the node. 160 us of a 2.81 ms pass, most of it the copy and the rest the
per-property `NODE_PROPERTIES` scan this hoists, which ADR-0218 had priced at 10 ns and rejected on
its own.

1. **The acceptance check returns the name it matched.** `name_in` hands back the `&'static str`
   out of `NODE_PROPERTIES`/`COMMON_PROPERTIES`/`BOX_PROPERTIES`, so a map holds the vocabulary's
   own name and the config's spelling dies with the comparison; `accepted_name` is the same for
   `animate`, which holds only the kind. Only a refusal copies the spelling, lossily, because a key
   that is not UTF-8 is one a refusal exists to name, and a non-string key is refused outright
   rather than run through `__tostring` and accepted under whatever that returns. Hashing is
   unchanged, a `&str` hashing its bytes, so what goes is the allocation, not ADR-0218's thirty
   lookups.
2. **A kind with no `NODE_PROPERTIES` row is refused there.** No row, no vocabulary, so no key to
   build a map from. That closes ADR-0218 decision 1's hole, where an unknown kind filled a map with
   config-chosen keys before the pass refused it. A child turns the refusal back into
   `UnsupportedNodeKind` and a surface into the roster `require_surface` teaches, so both read as
   they did.
3. **`Tween` and `animate` carry the same static,** because `retarget` writes the eased value back
   into the property map.

| rows | ADR-0218 | now |
|---|---|---|
| 12 | 0.28 ms | 0.25 ms |
| 125 | 2.81 ms | 2.65 ms |
| 500 | 11.8 ms | 10.9 ms |
| allocations a pass | 24,700 | 18,700 |

A quarter off the allocations against the column beside it, a third against the tree before
ADR-0218, where the pass is 22% down.

ponytail: `kind` is still a `String` per node per pass, and a kind is now resolved against
`NODE_PROPERTIES` before anything else, so it could be that row's own name.

Amendment (2026-09-16): built. `accepted_lists` returns the row's own name, so `kind` is a
`&'static str` on `VirtualNode`, `PreparedNode` and `ResolvedNode`: 18,645 allocations a pass down
to 16,390, and 8 bytes off every node in the retained tree. Worth about 1.5% of the pass, twelve
runs a side on a quiet machine, four of the five fixtures agreeing and the fifth inside the noise --
a first attempt on a loaded box could not resolve it at all. 23 of the 37 sites
were `&node.kind`, which compiles as `&&str` and coerces: `cargo check` passes a tree that
`clippy -D warnings` rejects.

## 0220. No build boots `dev-config` on its own, and `-c` shares `$OBELISK_CONFIG_DIR`

Supersedes ADR-0209, which left ADR-0208 one exception. `just run` already sets
`$OBELISK_CONFIG_DIR`, and the owner's `~/.config/obelisk` links to `dev-config`, so the baked path
bought nothing a debug binary needed. With nothing between them, `-c` overwrites
`$OBELISK_CONFIG_DIR` in the Supervisor and `OBELISK_CONFIG_ARG` goes.

## 0221. A derived signal keeps its function and sources as user values, not Rust fields

A Lua value held from Rust is a collector root, so `M.x = computed(..., function() ... M ... end)`
rooted `M` and every reload (ADR-0216) leaked the module: 3 MiB to 44 MiB over 602 reloads, and 89
5ms-budget failures from longer collector steps.

1. `computed`, `map`, `delay` and `pulse` store the function in user value 1 and sources from 2.
2. `from_userdata` returns a `Derived` handle; a read fetches user values only on a memo miss.
3. `get` and `map` are userdata functions, because a method's `&Self` has no userdata.

Rejected: clearing the old evaluation's functions after apply. It misses cycles built between
reloads, breaks signals kept in globals or `state`, and must exempt `persistent_table`'s cached keys.

| 3000 re-resolves, release | before | after |
|---|---|---|
| real config, 800 properties | 1105-1144 µs | 1091-1119 µs |
| 1500 derived signals | 2640 µs | 3089-3146 µs, +130 B a signal |

ponytail: `Delayed`'s held and `Pulse`'s last-seen value stay Rust-held. Upgrade: user values.

Amended by ADR-0224: built. Those values and `Delayed`'s pending one are user values; only the clocks
stay in Rust.

## 0222. Runtime state lives in one directory per Supervisor process

A second shell replaced the first's control socket, deleted it on exit, swept its tray icons and
shared its log and lock marker.

1. `$XDG_RUNTIME_DIR/obelisk/<supervisor pid>/` holds `control.sock`, `shell.log`, `instance.lock`,
   `config` and the icon spools; `$OBELISK_INSTANCE_DIR` hands it to Renderers.
2. Per-login facts stay shared: `obelisk/session-locked` (amends ADR-0060's path), the reboot marker,
   `persistent_table` files, thumbnails, stubs.
3. Live = an OFD write lock on `instance.lock`, probed with `F_OFD_GETLK`: flock and OFD locks do not
   see each other, and a flock probe must take what it tests. `O_CLOEXEC` keeps children off it.
   Start time is `config`'s mtime; pids wrap.
4. Startup clears a dead dir under its own pid and refuses a live one (another pid namespace). Other
   dead dirs stay until logout: a run's log and spools are kilobytes to a few MiB of tmpfs.
5. Instances are Supervisors. Renderers are never listed or addressed.
6. `set`/`toggle`/`call`: `--pid`, else the newest live on the resolved config, else without `-c`
   the newest live. `log`: `--pid` (a kept dead run too), else the newest live with a log, else the
   newest dead run; `-c` narrows. An inherited `$OBELISK_CONFIG_DIR` or `$OBELISK_INSTANCE_DIR` never
   counts.
7. `log -f` picks once and opens `instance.lock` once, so it ends with that Supervisor even when a
   new one reuses the pid.
8. Amends ADR-0199: no log lock, truncation or re-open handling. A Renderer respawn appends; a
   lingering Renderer no longer extends a follow.
9. `-d` waits up to 5 s until the child holds its lock and has its log, then prints its pid.

Rejected: per-config hashed dirs refusing a second shell on one config; oldest-first commands;
Quickshell's `by-id`/`by-pid` symlinks, ids, `--newest` and JSON; flock.

ponytail: a running shell does not notice the marker a killed lock holder left. Upgrade: watch it.

Amended by ADR-0226: `log` names the live shell it picked, and `--pid` with `-c` is refused.

Amended by ADR-0227: decisions 1, 3 and 4. The directory is `<pid>-<start ms>`, start time comes from
the name, and nothing is ever cleared.

Amended by ADR-0228: decision 6's "an inherited `$OBELISK_CONFIG_DIR` never counts" holds at the
spawn too: what the shell launches inherits neither variable.

Amended by ADR-0391: decision 2's `session-locked` is per compositor, not per login.

Amended by ADR-0400: a protocol-mismatch re-exec resolves `-c DIR` again, as a cold start in a
new instance dir.

## 0223. A `persistent_table` file is watched, and a change on disk wins whole

Amends ADR-0136 decision 2: a hand edit or another shell's save went unseen, and the next save
reverted it.

1. Watch the parent directory for `CLOSE_WRITE | MOVED_TO`, filtered by name: in-place writes, `sed -i`,
   vim's backup rename and our own rename all end in one of them.
2. Content other than what this shell last read or wrote is someone else's edit: memory becomes that
   file plus defaults, and unsaved writes are dropped. Pushed only when it differs, so our own save
   echoes nothing.
3. An unparseable or unreadable file keeps the last values, logs once and is never saved over. Once it
   parses, rule 2 applies, so the fix wins over writes made meanwhile.
4. Deletes and `MOVED_FROM` are ignored; a file missing at save is written from memory.

ponytail: two shells on one file drop each other's writes still inside the save debounce. Upgrade:
merge per key against the last disk copy.
No debounce on events, so a truncate-then-write can log one transient parse error.

Amended by ADR-0225: the latch clears on any read that loads, so the same breakage logs again.

## 0224. A `delay`'s held and pending values and a `pulse`'s last-seen value are user values too

ADR-0221's `ponytail:`, built. `DelayCell.held`, `DelayCell.pending` and `PulseCell.seen` were Lua
values held from Rust, so each was a collector root: a held or pending table reaching its module
leaked that module on every reload (ADR-0216).

1. They live in user-value slots `HELD_SLOT`/`PENDING_SLOT` after `FIRST_SOURCE_SLOT`. Only the
   clocks stay Rust-held, as `Rc<Cell<Option<Instant>>>`, because an `Instant` roots nothing.
2. `read_derived` loads the slots into a `DelayCell`/`PulseCell`, runs the existing `follow`/`fire`
   and writes them back, so the hold, debounce and window logic is untouched.

The leak regression test gained three shapes: `delay` and `pulse` over a `map` returning the module,
and `delay` returning a fresh `{ m = t }`, which is the one that exercises `PENDING_SLOT`. Each fails
without the fix.

| Renderer PSS, `--profile=20` | fresh | 200 reloads | 400 reloads |
|---|---|---|---|
| owner's config | 68.0 MiB | 75.4 MiB | 75.0 MiB |

The first rise is warm-up and reloads are flat; ADR-0221 measured 3 MiB to 44 MiB over 602 reloads
before its fix.

ponytail: the per-read cost of the extra slot reads and writes is unmeasured, and no bench covers
`delay` or `pulse`.

## 0225. A store's parse-error latch clears on any read that loads, and the recovery is logged

Amends ADR-0223 rule 3's "logs once". In `sync`, `save || store.error.take().is_some()`
short-circuited, so a repaired file first seen by a save left the latch set and the next identical
breakage logged nothing. The latch now clears whenever `load` returns `Ok`, `Ok(None)` for a deleted
file included -- readable is the condition, not parses -- and logs `storage: <path> is readable again`
once. Confirmed by a test that breaks, reads, fixes, saves and asserts the latch is clear.

## 0226. `obelisk log` says which live shell it picked, and `--pid` refuses `-c`

Amends ADR-0222 decision 6, which left two silent outcomes: `log` with several live shells printed
one of them with nothing saying which, and `obelisk log --pid 300 -c /b` printed pid 300's log with
exit 0, ignoring the `-c`.

1. `select_log` returns the chosen instance plus an optional note, and `main` prints the note to
   stderr, so `log -f | grep` stays clean. Only live runs with a log are counted; the dead-run
   fallback has nothing to choose between and stays silent.
2. `set`/`toggle`/`call` stay silent. A keybind has nowhere to show a note.
3. `--pid` with `-c` is refused at parse time, exit 2, as `list -c` already was: `--pid` names one
   shell, so a `-c` beside it can only be ignored or contradict it.

Rejected: keeping the silent win, which is what Quickshell does; and a note from
`set`/`toggle`/`call`, whose stderr a keybind swallows.

## 0227. A runtime directory is named `<pid>-<start ms>`, so `claim` never deletes

Amends ADR-0222 decisions 1, 3 and 4. `claim` cleared a dead directory under its own pid, and
decision 3's lenient `is_live` read a live shell whose `instance.lock` could not be opened as dead:
a second `claim` succeeded and `remove_dir_all` took the running shell's log with it.

1. The directory is `runtime_root()/<pid>-<start ms>`, unique per run, which removes the reason to
   clear anything. `claim` creates it non-recursively, so the impossible collision is an
   `AlreadyExists` and never a delete. It went 24 lines to 11, and the commit is net -11.
2. `list` reads pid and start from the name instead of `config`'s mtime, and `take_lock` reports
   contention as an error rather than `Ok(false)`.
3. `is_live` stays lenient, because only listing reads it now.
4. `list` also ignores a name claiming a future start. `checked_add` alone does not help:
   `u64::MAX` ms is inside `SystemTime`'s range, so `1-18446744073709551615` parsed to a start about
   584 million years out and outranked every real run in `list`, `log`, `set`, `toggle` and `call`.
   Same-user mischief or a stale artifact, not an external trust boundary.
5. `list` gained a DIR column, because the pid alone no longer locates the directory.
   `docs/lua-api.md` and `cli::HELP` list the columns.

Rejected: keeping `<pid>` and only tightening `claim`'s error handling, which fixes the delete and
keeps the check that caused it; Quickshell's `by-id`/`by-pid` symlinks and opaque ids, already
rejected by ADR-0222.

ponytail: two Supervisors sharing a pid within one millisecond, from separate pid namespaces, now
fail with a bare `AlreadyExists` instead of a named refusal. Dead runs still stay until logout.

Amendment: item 4 keeps a future start while its lock is held, since the clock can step back under a running shell.

## 0228. Every Renderer is told its instance dir, config and profile, rather than inheriting them

All four `unsafe { std::env::set_var }` are gone.

1. `claim` returns its directory, in-process callers take it as a parameter, and
   `shared::control_socket_path` takes it instead of resolving it.
2. `generation::Renderer { path, env }` passes `OBELISK_INSTANCE_DIR`, `OBELISK_CONFIG_DIR`,
   `OBELISK_PROFILE` (only when set) and the generation id to the boot spawn and every respawn
   alike. `spawn_group_leader` takes `OsString` values, so a non-UTF-8 config path survives.
3. Deliberate consequence: processes the shell launches no longer inherit the shell's config or
   instance directory, so ADR-0222 decision 6's "an inherited `$OBELISK_CONFIG_DIR` never counts" is
   true at the spawn and not only in the selector. A shell's own children are clients like any other,
   and a script wanting its own shell passes `-c obelisk.config_dir` or `--pid $PPID`. A
   user-exported `OBELISK_CONFIG_DIR` for the login still reaches children, on purpose.

Rejected: Quickshell's startup environment snapshot, where a Supervisor started from another shell's
terminal passes the outer shell's values on; and unsetting the variables in each spawn helper, which
every new spawn path would have to remember.

ponytail: `capabilities::shm_icons` reads a `OnceLock<PathBuf>` set once in `run_supervisor` instead
of taking the directory as a parameter, because threading it down would touch `Capabilities::new`,
nine notification delete sites and the tray code. An unset global fails closed: no delete, an
`io::Error`.

## 0229. Diagnostics are stamped and levelled where they are written, not where they land

ADR-0199 said "there are no log levels here to filter by". There are now, because there was no clock
either: only `--profile`'s periodic `t=NNNs`, so nothing could be placed closer than the 120 seconds
between two reports, or against `journalctl` at all.

1. **The existing macro is the funnel.** `shared`'s `eprintln!` already shadows std's in both
   binaries, and a `macro_rules!` body expands in the caller's context, so `module_path!()` names the
   module that had the thought. `error!`/`warn!`/`info!`/`debug!` join it, and the clock, subsystem,
   colour and filter all follow from that without a call site spelling any of them. Imported by path:
   `#[macro_use]` is `cfg(not(test))` in both crate roots, so its names fail under test.
2. **`OBELISK_LOG`**: a bare level sets the default, `name=level` moves one subsystem, `off` silences
   it. An env var, not a flag, so it reaches the Renderer without `--profile`'s plumbing (ADR-0228
   decision 2). An unparseable item is named, since a typo otherwise reads as a subsystem gone quiet.
3. **Colour only on a terminal, asked after `capture`.** Not ADR-0199's rejected `is_terminal`: that
   one chose which descriptor to take over, where a redirect answers wrongly. This one decides escape
   codes alone, by which point stderr already points where it is going.
4. A diagnostic that beats `init` prints unstamped rather than not at all.

Rejected: stamping at the sink. ADR-0199 refused that thread for teeing already, and it would stamp
only detached runs and block every `eprintln!` in the shell if it ever stopped draining. Also the
`log` facade, already in the lock: adopting it means replacing the macro that is already the funnel,
at every call site, to gain an indirection.

ponytail: femtovg's and wayland-sys's own `log` records stay invisible. A shim into `emit` would
surface them, and needs its own default-off filter or it buries everything above it.

## 0230. The engine is Mantle, and this file keeps saying Obelisk

Obelisk shared `/usr/bin/obelisk` with an unrelated AUR package, and the first release was about to
make the name permanent: one user, no tags, nothing packaged yet. Renamed to Mantle -- the layer
everything else rests on, and the mantle a shell takes up -- while that was still free.

1. **Every entry above this one keeps the old name.** An ADR records what was decided when it was
   decided; rewriting 111 mentions would make the record say something that was never true.
2. **Everything else moved**, public surface included: `MANTLE_*`, the `mantle_*` shader entry
   points config shaders define, the layer-shell namespaces, `/etc/pam.d/mantle`, `~/.config/mantle`.
3. **No migration.** An install from before this finds none of those paths and fails at PAM rather
   than at startup. Moving them is the one user's job.

Rejected: keeping `obelisk` with `conflicts=('obelisk' 'obelisk-bin')`. It works today and costs
nothing, but a file conflict is not negotiable in `extra`, so it trades a free rename now for a
breaking one later.

## 0231. The Supervisor owns `org.freedesktop.ScreenSaver`, because that is where a browser's video hold goes

A film played in a browser did not stop the countdown, and the screen locked. The browser is a
native Wayland client, takes no `zwp_idle_inhibitor_v1`, and calls `portal.Inhibit.Inhibit` with
flags 8 (idle) and `reason = "Playing video"`. xdg-desktop-portal hands that to its GTK backend,
which resolves an idle inhibit to `org.freedesktop.ScreenSaver.Inhibit`. Nothing owned that name,
so the hold reached nothing; a stub owning it caught the browser's `"Playing video"` and
`"Playing audio"` on the next play. Gecko tries that name before the portal, so owning it covers
both routes. kscreenlocker, niri and noctalia own it too.

1. **Both object paths, `DoNotQueue`.** `/org/freedesktop/ScreenSaver` and `/ScreenSaver`, because
   KDE registered both and clients have split across them ever since. A session already running a
   screensaver daemon keeps the name: queueing would claim it mid-session and answer for holds this
   shell never saw. Losing it is a `warn!`, never a failed Supervisor (ADR-0033's shape).
2. **A client's hold takes the same logind fd `idle:inhibit` takes.** One more entry in the existing
   refcount, so `BlockInhibited` turns true, the ADR-0139 gate closes, and thresholds already idle
   are taken back. A second boolean into `IdleGate` would race one answer between two sources, and
   would leave logind's own `IdleAction` unaware.
3. **Every screensaver client is one holder at the top of the `u32` range.** Generation ids are
   handed out from 1 upwards, so a config reload's `reset_registrations` cannot reach that entry and
   drop a film's hold. Cookies sit beside the counts under the one lock, so the roster and the
   refcount cannot drift; an unknown cookie moves neither.
4. **`who` is the application name as passed, which is empty through the portal.** The peer is the
   portal, not the application, so naming it would be a guess; `why` carries the client's reason and
   is usually the only label there is. This shell's own logind row stays excluded (ADR-0141), so
   these names reach a config only through the roster.
5. **A departed peer's holds are released**, filtered bus-side on an empty `new_owner`. A player
   that crashes mid-video sends no `UnInhibit`, and nothing else would drop what it held.

Not built: `GetActive`/`ActiveChanged`, which no inhibiting client calls, and
`org.freedesktop.PowerManagement.Inhibit`, which Gecko reaches only when the first name is unowned.
An application dying behind a portal that survives it is invisible here, because the peer holding
the cookie is still on the bus.

Nothing in the engine classifies what is playing. Every implementation surveyed relays what clients
declare, and guessing from media metadata guesses where the application already answered.

## 0232. A threshold handle cancels one registration, and the Renderer decides when the Supervisor hears about it

`register_threshold` had no counterpart, so a config changing a lock timeout from five minutes to
ten left both registered and still locked at five. Configs worked around it by registering one short
threshold and counting seconds in Lua.

1. **The handle is Renderer-side.** `register_threshold` returns an integer; `cancel_threshold`
   drops that one callback pair. The Supervisor's fan-out holds one entry per generation per
   duration (ADR-0160 decision 8), so it cannot tell two registrations at one duration apart, and
   nothing on the wire needs to. The Renderer sends `cancel` only when its last callback at that
   duration goes, which is exactly when the listener has no user left.
2. **Cancel destroys the listener, a reload keeps it.** `take_unused_listeners` already reaps a
   duration nothing is registered at; cancel is the one path that reaches it while the generation
   lives. The opposite of ADR-0159's rule, and for its reason: a reload asks for the same duration
   again, so a listener recreated past its timeout would fire `idled` on an already-dimmed screen,
   while a cancel says nothing wants it and a later registration deserves a timer starting then.
3. **An unknown handle is a no-op**, so cancelling twice is safe and handles are never reused.

This does not make two registrations at one duration independent. The later one still inherits a
partly elapsed timer and misses an `idled` the shared listener already sent; that needs a listener
per registration, and `wayland_inhibited`'s pairing (ADR-0160) keys listeners by duration today.
The gate's `idled` set keeps the cancelled `(generation, threshold)` until the generation is reaped,
which replays an `Idled` to no callback: bounded by distinct durations, and a no-op when it lands.

Amendment: wlroots, Smithay and Hyprland start a new listener's timer at creation, so none fires
at once, and the shared timer counting from last input is the contract. The missed `idled` is
caught up in the Renderer: a registration joining an idled duration runs `on_idle` at once.

## 0233. An animated GIF plays from its cache slot, paced by a repaint the cache asks for

`image { source = "cat.gif" }` did not decode at all: the `image` crate was built without its `gif`
feature. Turning that on decodes one frame, which is where a still image would have stopped.

1. **Every frame decodes at once, straight to textures.** A GIF frame is a delta over its
   predecessor's disposal, so frame 40 cannot be produced without the 39 before it and no frame can
   be fetched on demand later. `thumbnails::Slot` is skipped for the same reason: it holds one
   surface per path and would answer frame 0 forever. Each frame still takes `stored_size` and
   `crop_to_box`, so a GIF in a 200px box costs 200px per frame rather than the source.
2. **The slot holds N textures under one charge.** `Slot::Ready` carries each frame's `ImageId` with
   the delay after it, their bytes summed as one figure against the texture budget, and the instant
   frame 0 went up. Eviction frees all of them. A still is the same shape with one frame at a zero
   delay, so nothing else in the cache has an animated case to handle.
3. **The ceiling is three screenfuls, not a constant.** ADR-0182 already derives a texture budget
   from the displays because no constant is right for an engine other people's shells run on, and
   an animated source is the same problem one order up: 84 frames of a 480x270 GIF wallpaper is
   43 MB, which a fixed 16 MiB would have shown as a still on every machine. Past the cap only
   frame 0 is kept, because a config naming a 500-frame file wants a picture more than an error.
4. **The next frame is the repaint `take_deferred` already owed, carrying an instant.** Two GIF
   frames build a byte-identical display list, so `paint_surface`'s `unchanged` check skips the draw
   and nothing arms a frame callback. `ImageCache::deferred` and `TrackedSurface::stale` become
   `Option<Instant>` instead of `bool`: the paint that drew frame *n* records when *n+1* is due, and
   the poll loop's timeout takes the soonest across mapped surfaces alongside the signal and timer
   deadlines it already reads (ADR-0185's mechanism, ADR-0124's idle rule). A bare flag would have
   repainted a 10 fps GIF at the display's refresh rate. The turn profiler learned the same thing:
   a turn that swapped a surface is not idle, whatever asked it to.

No `play`, `pause` or loop count on the node. A GIF plays and loops; nothing has asked to stop one,
and the frame index is a function of elapsed time with no state a config could set.

## 0234. `.svgz` inflates under the engine's own cap; SVG `<text>` stays off

`resvg` was declared with no features at all, so a gzipped `.svgz` drew blank. Turning `svgz` on
adds no crate: flate2 is already compiled here for `png`.

1. **`rasterize_svg` inflates, not `usvg`.** `usvg::decompress_svgz` is a `read_to_end` with no
   ceiling, and deflate reaches 1032:1, so `MAX_SVG_BYTES` bounded only the file on disk: a few
   kilobytes could ask for 8GB on the dispatch thread. The gzip magic is inflated through the same
   capped read `read_capped` uses, so one number bounds the plaintext either way. It also puts
   plaintext in front of `tinted_svg`, which rewrites bytes rather than a parse (ADR-0072).
2. **`text` is not worth what it links.** It pulls a second fontdb (0.24 against cosmic-text's
   0.23) and a second harfrust, five crates in all. The version split also means the shaping
   worker's `Database` cannot be handed to `usvg` at any price, so the only shape left is a second
   database the config never declared families for.
3. **And it would bring a staleness bug.** `CacheKey` is path, box, mtime, tint and cropped. An SVG
   rasterized while `family_for` had resolved N families keeps those glyphs for the life of the
   process, so text support means a font generation in the key and a way to publish the face set
   from the shaping thread to the decode pool. Icon themes ship paths; an asset that wants text
   converts it to paths and keeps the font its author chose.

Amendment (2026-09-30): decisions 2 and 3 are reversed; `text` is on. fontdb is now a single 0.24,
so the shaping worker answers with an `Arc` snapshot of its own `Database` and SVG decoding adds no
second font set. Vector `CacheKey`s carry the font generation. On a bump, only SVGs whose decode
asked for a font, plus queued vector decodes, are evicted; text-free icons are re-keyed and keep
their pixels. SVG text sees only faces the shaping worker already loaded; it never asks
fontconfig itself.

## 0235. A GIF is one texture and its frames' changed rects, not N textures

ADR-0233's N-texture slot made a 1920x1080, 86-frame wallpaper 713 MB, past `frame_cap` at any
sane budget, so it fell back to frame 0 forever. Measuring that file's per-frame changed area
(numpy bounding box over `-coalesce` output) gives a median of 1%, mean 12%, max 61% of the
frame -- most of a GIF's cost is redrawing pixels that did not change.

1. **Decode through `gif` directly, not `image::AnimationDecoder`.** `image`'s decoder composites
   each frame's declared `left`/`top`/`width`/`height`/`dispose` into a full frame and discards the
   rect. `gif` (already compiled -- it is what `image`'s `gif` feature uses) hands that rect over,
   so `decode_gif` composites it once, itself, exactly as `image` does: `Keep` carries a frame's
   pixels forward, `Background` clears its rect to transparent before the next frame, `Previous`
   restores the rect to what it held before this frame drew. All three are one match arm each,
   not disproportionate the way this ADR's first draft worried they might be.
2. **The slot is one `ImageId`, replayed forward.** `Slot::Ready` keeps the base frame's own bytes
   (to re-upload on loop wrap) and each later frame's rect, and `ImageCache::showing` moves the
   shown index with `Canvas::update_image` -- the same partial upload `text/atlas.rs`'s glyph atlas
   already relies on. `resident_bytes`/`trim` (ADR-0182) now charge one frame's bytes per animated
   source, same as a still, because that is what is actually on the GPU.
3. **A box that scales or crops the source keeps one texture but not the smaller rects.**
   Thumbnailing a sub-rectangle on its own would seam at its edges, where a triangle filter needs
   neighbours outside it. That path re-scales the whole canvas per kept frame and stores it as one
   full-frame delta -- the bytes ADR-0233 always spent, still collapsed to one texture, just not
   the wallpaper-sized win. Every source goes through the same replay mechanism; only the delta
   size differs.
4. **Kept deltas have their own decode ceiling and are charged to `resident_bytes` all the same.**
   `ANIMATION_BUDGETS * texture_budget` bounds what `decode_gif` keeps -- eight screenfuls, not the
   three that bound the GPU, because these are host bytes: three kept 52 of the measured file's 86
   frames and the loop jumped where they ran out. Past the ceiling, trailing frames are dropped
   rather than the whole animation.
   Those bytes are then counted in `resident_bytes` beside the texture's, because `trim` is the
   only thing that drops an entry. Charging the texture alone left a switched-away wallpaper's
   134 MB resident for the life of the process: its 7.9 MB texture never moved the budget, and
   `evicted` stayed 0 across a measured 45 seconds. A *shown* source is pinned by its surface's
   paint list and is exempt from eviction either way, so the pins already cover what keeping these
   out of the pool was meant to protect.

`frame_cap` and the truncate-to-1 fallback are gone: a byte-metered delta is never worse than a
full frame, so nothing needs the "eating the budget or failing" tradeoff they existed for.

Amended by ADR-0317: `thumbnail` was box sampling, so decision 3's triangle filter only became
true with bilinear, whose reach of one stored pixel past a change grows every scaled delta by one.

Amended (#74): a delta is the part of the frame's declared rect whose pixels changed, joined to its
disposal, so a full-size frame from an encoder without frame optimisation keeps only what changed
(an ImageMagick clip held 25.9 -> 1.4 MB). A `Previous` restore that drew nothing is dropped.

Amended (#164): a native delta (nothing scaled, nothing cut, whatever the fit) is kept as one byte
a pixel into its own palette when it has at most 256 colours and that is smaller, and expanded one
delta at a time in `replay`; upload premultiplies the palette. A 100-frame 480x270 clip: deltas
51.3 -> 12.9 MB, renderer RSS 154 -> 117 MB, for 20 ms more decode per 100 frames and 0.13 % of a
core during playback.

Amended (#164): a `Background` disposal is no longer joined to the next delta whole. The clear is
folded into the next frame's blend over the last shown canvas, and the delta is the bounding box of
the pixels that changed; a `Previous` restore is armed only when it changes a pixel. The `image`
crate's moving-square clip: 12.8 -> 0.45 MB held, decode 62 -> 27 ms. Rejected: snapshot the union,
clear, blend, then diff (~10 lines instead of ~70), 47-76 % slower decode on `Background` clips.

## 0236. A plain `textfield` gets a caret and a selection; the masked one gets neither

ADR-0064 and ADR-0092 both closed with "no caret in this pass", and the pass they deferred left an
append-only field with a `│` glyph pasted onto the end of the drawn string. That glyph is deleted
here.

1. **Deletion is by grapheme cluster, in both fields.** `Backspace` removed one `char` in the plain
   field and one UTF-8 scalar in `SecureBuffer`, so an `e` with a combining acute lost its letter
   and kept its accent, and a family emoji lost one member per press. `unicode-segmentation` is
   already resolved through cosmic-text, so declaring it compiles no new crate.
   `SecureBuffer::grapheme_count` moves with it: the dot count has to fall by exactly one per
   keystroke, which supersedes ADR-0064 decision 1's "count Unicode characters".
2. **Caret and selection live beside the draft, not in the tree.** `FocusedTextField` gains
   `(anchor, caret)` byte offsets, the way ADR-0069 keeps a scroll offset next to what it scrolls.
   The draft is already outside the resolved tree (ADR-0092), and a caret that re-resolved the
   scene would relayout every surface per keystroke.
3. **The caret is a filled rect, drawn by the painter that placed the glyphs.** `Draw::Text` carries
   the two offsets and `TextPainter::draw_text` fills a bar at the caret and a 30%-alpha band behind
   the selection, both in the field's own `foreground`. Paint is the only place holding glyph
   positions, so the alternative was threading the shaping handle through `paint::build` and
   splitting one node's draw into three commands. The underline of ADR-0104 already fills rects
   from the same glyph positions in the same loop. The caret does not blink: a still one costs no
   timer and no repaint.
4. **No new Lua property.** A caret in a colour other than the text it sits in, or a selection band
   a config names, is a property nothing has asked for; both derive from `foreground`. There is no
   `read_only`, no `on_select` and no Lua-visible selection range either.
5. **The masked field keeps exactly its model.** No caret index, no selection, no click-derived
   position. Paint receives a count and nothing else (ADR-0064), and a position inside a secret
   would say where in the password the user is, which the count does not. Its `Zeroize` guarantees
   are untouched: `pop_grapheme` still scrubs before it truncates.
6. **Shift is the only modifier read.** `update_modifiers` was empty; it now records Shift, which
   turns an arrow or a press into a selection. Nothing else is a key handler, and ADR-0050 still
   adds none.
7. **Not `cosmic_text::Editor`.** The one `FontSystem` lives inside the shaping worker and is
   reachable only by channel (ADR-0039), while `Editor::action` takes `&mut FontSystem` per call.
   Adopting it means a blocking round trip per keystroke plus retained state on a deliberately
   stateless worker, or a second `FontSystem`. Four boundary functions are less code than either.

Left alone: undo, paste, and word-wise motion, none of which has a consumer. ADR-0092 decision 2's
line on dead keys and compose sequences also stands as written, unverified: SCTK feeds every keysym
through `xkb::compose::State` before the `utf8` this engine reads, so the line may be stale, but
proving it needs a physical key press on a compose layout.

**Amendment: the caret blinks.** GTK's `gtk-cursor-blink`, `-time` and `-timeout` from
`settings.ini` (defaults on, 1200 ms, 10 s), read once at start. Any field input restarts it showing;
past the timeout it holds on and arms no wake. Off drops the bar alone, so the selection and the
line's scroll to the caret hold still. A flip changes only that `Draw::Text`, so swap damage (ADR-0063
amendment) re-blurs a caret-sized strip, not the layer.

## 0237. Every shell writes a log, and a descriptor with somewhere to be is copied rather than replaced

A shell started from a terminal wrote no `shell.log` at all, so `mantle log` fell through to the
newest dead run (ADR-0222 decision 6) and answered a question about a live shell with a corpse four
minutes old. It said so — `no shell is writing ...; this is the last run's output` — but never that
a live shell existed and was printing to a terminal, because `select_log` filters on `has_log` and
a live shell without one is invisible to it. The one message that explains the situation, `print`'s
`a shell with a terminal or a redirect writes there instead`, is unreachable for exactly this case.

1. **`capture` always creates the file.** A run's log existing is not conditional on how it was
   started. This is what makes ADR-0222 decision 6's "newest live with a log" mean "newest live";
   `has_log` stays for directories older builds left without one.
2. **`/dev/null` is replaced, anything else is copied.** Per descriptor, so
   `mantle >mine.log 2>/dev/null` still fills `mine.log`. A copied descriptor becomes a pipe that a
   thread drains into both the log and wherever it pointed before.
3. **Amends ADR-0199's third bullet.** The pump thread it rejected is taken, and the cost it named
   is real: bytes still in the pipe when the process aborts reach neither destination, so a panic
   under a terminal lands on screen but not in the file. Confined to runs that have a terminal
   showing it — a detached or compositor-started shell keeps the plain `dup2` and its unbroken path
   from panic to file, and those are the runs whose logs get read later. `ponytail:` a drain that
   outlives the writer has to be a second process, as `MANTLE_PAM_WORKER` already is.
4. **Colour leaves the macros.** `shared::log::init` asked whether stderr was a terminal; after
   `capture` it never is, so `Config.colour` was always false and its branch unreachable. Deleted.
   The file holds plain bytes (ADR-0229) and whoever prints them paints them: `mantle log` through
   `colourise`, and a copied descriptor through the same function on its way out.

ADR-0199's runaway-`eprintln!` ceiling widens: a terminal run now fills `$XDG_RUNTIME_DIR` too,
where it used to cost nothing. Still a bug bounding a bug, and still not worth a size check in the
write path.

## 0238. A chord is matched by where the key is, not only by what it types

Ctrl+A did nothing while an Arabic layout was active. The chord was matched on `Keysym::a`, and
under a non-Latin layout that key carries the layout's own letter, so it never matched — losing
select-all to exactly the people most likely to be typing in one. Amends ADR-0236 decision 6, which
read Shift alone.

1. **Ctrl reaches four bindings and no more.** A selects the draft, Backspace and Delete erase a
   word, Left and Right move by one. Every other chord belongs to the compositor, and swallowing it
   here would take it from them.
2. **Matched by keysym or by evdev code.** `KEY_A` is what the Wayland key event carries whatever
   the layout prints on it. Keysym first, so a layout that moves the key where the keysym follows
   is still right; position second, so a layout that renames it is too. A layout that does both at
   once is nobody's, and is not worth a keymap lookup.
3. **One `Erase(Motion)`, not a key per reach.** Backspace, Delete and their Ctrl chords differ
   only in how far they reach, and a word motion is the same distance a Ctrl+arrow moves. Delete
   reached nothing at all before this.
4. **A word takes the space before it.** One press crosses the gap and the word together, or
   clearing a line costs two presses per word.
5. **The masked field keeps the backwards erase alone.** Every other reach is measured from a
   caret, and a secret holds none (ADR-0064).

## 0239. A codepoint the chain cannot draw fetches a face that can

`notify-send "♡ ..."` drew a box. Nothing in the declared chain carried U+2661, and `text::fonts`
loads only the families the chain names (ADR-0043 decision 2), so cosmic-text had no face to fall
back to — where a toolkit linking libfontconfig reaches across the whole system. A shell draws text
it did not write: notification bodies, MPRIS titles, window titles. Curating a chain against
arbitrary remote text is not something a config can do.

1. **Glyph 0 is the signal.** `.notdef` is every sfnt font's box, so the shaper reports the first
   codepoint that reached one. Read whether or not the request keeps its glyphs: a string measured
   as a box and painted as a letter is laid out wrong.
2. **One `fc-match :charset=<hex>`, then shape again.** ~10ms warm, once per codepoint per process.
   Both outcomes are remembered, so a codepoint nothing on the system covers costs one lookup
   rather than one per measurement — the bargain ADR-0144 already struck for a family that is not
   installed.
3. **`loaded_paths` is the substitution check.** fontconfig substitutes rather than failing here
   too, and a codepoint carries no family name to compare the answer against the way a chain entry
   does. The shaper reached this codepoint having already tried every face in the database, so an
   answer among them is fontconfig declining, not a face worth loading twice.
4. **Every box in a string is reported, not the first.** One codepoint nothing on the system
   covers would otherwise hide every box behind it — `한국어 ภาษาไทย` on a machine with no Korean
   face left the Thai unexamined, though 112 installed faces could draw it. One pass covers what it
   can and shapes again only when a face actually arrived, so a string is fully covered before its
   measurement is cached. It terminates because a repeat pass happens only when a file the database
   did not have was loaded, and a codepoint that cannot be covered is remembered. The memo is
   cleared by `set_chain` and nothing else: a rescue is noticed *after* the measurement, unlike
   ADR-0144's family load, which resolves before it.
5. **fontdb maps rather than reads.** A rescued face costs its touched pages, not its file size,
   which is what makes a 32MB CJK collection an acceptable answer to one character.

ponytail: the face is whichever one fontconfig ranks first, which is the system's declared font
policy and not always the one a designer would pick — on a machine carrying Font Awesome,
`fc-match :charset=1f600` answers with it rather than an emoji face. A shell that cares names the
family in its chain, where the choice is its own. The fix if that stops being enough is asking
fontconfig for the codepoint's script as well, which needs a Unicode script table this workspace
does not carry.

## 0240. `image.source_blur` blurs the source once at decode, because the source never changes after that

`blur` (ADR-0195) asks the compositor to blur what it draws behind a node's box; it cannot blur the
node's own pixels; an `ext-background-effect-v1` region never touches the surface's own content. A
lock screen's backdrop and a "frosted" picture both want the second thing: an `image` that is
itself blurred, not glass over whatever is behind it.

1. **One CPU pass, at decode, not a GPU pass every repaint.** The blur runs inside `decode()`,
   before upload; the blurred result is cached and uploaded exactly like an unblurred texture, so
   every draw after the first is a plain `Paint::image` fill. Nothing about `canvas`, femtovg, or
   the paint walk changes. This decode runs once per source; a source that keeps changing on its
   own (a video, a live-updating wallpaper) is out of scope, and re-blurring it every update is not
   built. `decode()` itself runs on a pool thread only under `async = true`; the default
   `async = false` runs it inline, on the same Wayland dispatch/config-VM thread every decode
   already blocks under ADR-0039 — a `source_blur` there adds to that block, which is why decision
   5 below picks the cheaper of two blur algorithms specifically to keep it small.
2. **`blur_px` joins `CacheKey`, zeroed for an animated source.** A sharp and a blurred draw of the
   same file and box are different slots, the way `tint` and `cropped` already are. Eviction and
   pinning already match coarser than the full key — by path and box alone (ADR-0183) — so one pin
   still protects both. `ImageCache::image` zeros the field before it reaches the key when
   `is_animated` — see decision 6 for why a GIF's blur is always zero regardless of what
   `source_blur` asked for; keying it as asked would otherwise store the same animation twice.
3. **`source_blur` is logical pixels, converted at paint time like `box_px`, through a floor of 0
   and not `physical_edge`'s floor of 1.** That floor is right for a box, which always covers some
   area; wrong for an effect that is legitimately off, which would otherwise blur every `image` by
   one physical pixel whether or not `source_blur` was ever set. It is a physical-pixel count in
   the source's own stored raster, before `fit` places it (`stored_size` never upscales and always
   covers): exact under the default `"cover"` at the source's native size or smaller, and scaled
   along with the source under `"contain"` or a source `stored_size` upscales to cover its box.
4. **Passed straight through as the blur's `sigma`.** No radius-to-sigma conversion: one number,
   one meaning, nothing to get backwards translating between them.
5. **`imageops::fast_blur`, not the exact `imageops::blur`.** Both assume premultiplied input for a
   non-constant alpha (a straight-alpha raster is premultiplied first, and the result is handed
   back already in that state so `upload` does not do it twice) and both assume scene-linear light,
   which sRGB source pixels are not — a known, accepted approximation error at high-contrast edges,
   the same one the compositor's own blur makes. They differ in cost: the true Gaussian is a
   separable FIR whose time scales with sigma and whose peak working set measured ~12x a 3840x2160
   raster (421 MB), which at `source_blur` past 20 on a 4K panel is a multi-second stall on
   whichever thread decision 1 already blocks. `fast_blur`'s three box passes cost the same
   regardless of sigma (~500 ms at 4K, sigma 4 through 40 alike) and peak under 3x the raster.
6. **An animated GIF ignores it, silently — decision 7's rule from ADR-0195 for a capability a
   config asked for and the pipeline does not have.** `decode_gif` keeps only each frame's changed
   rect against `ANIMATION_BUDGETS` (ADR-0235); a blur samples past that rect's edge, so blurring
   it correctly means storing a whole frame per delta, undoing exactly the saving that budget
   exists for. `decode`'s call into `decode_gif` never passes `blur_px`, so the decode is a
   structural no-op; decision 2 makes the cache key agree.

Rejected: a GPU offscreen pass reusing `draw_clipped`'s scratch targets and a fragment shader like
`image_shader.rs`'s transitions. Right for a live effect, wrong for a static one — it would pay a
render-to-texture and a two-pass shader on every repaint for a picture that never changes, where
one CPU pass at decode is free on every frame after the first.

Rejected: blurring the composited GIF frame and re-storing it, keeping the animation. Correct, but
`decode_gif` exists (ADR-0235) because whole frames blew the 128 MiB animation budget at 16 of 86
kept; blurring only grows each frame. An animated blurred source, if ever wanted, is this path plus
its own much smaller budget, not a default that taxes every other animation's ceiling.

Not built: covering a `source_blur`-only change the way `retain` covers a `source` change. `retain`
and the dissolve it feeds compare `displayed_source` against `source` — one string — so a node that
only changes `source_blur` is invisible to it and blanks until the newly blurred texture lands, same
`retain = true` or not. `source_blur` is meant to be set once per `source` and left there, matching
decision 1's "not built" for a source that keeps changing; if it needs to be live, `displayed_source`
becomes a `(source, blur_px)` pair, not a rename or a wider condition alone.

## 0241. PAM worker: relay every prompt instead of replaying one password

ADR-0028 read one password before the transaction and answered every `masked_prompt` with it;
`prompt` (echo-on) returned `ConversationError`. Fingerprint, 2FA and an expired password each need
a second round.

1. **Wire: `shared::PamMessage`, alongside `PamOutcome` on the same pipes.** `Prompt { text, echo }`
   and `Outcome` are the worker's; `Response { secret }` is the Supervisor's only reply. Same
   4-byte-length-prefixed JSON as `PamOutcome`, so `exchange_over`'s reap, timeout and post-mortem
   logic needs no change.
2. **Worker: one `RelayConversation`, no captured password.** `masked_prompt` writes a `Prompt` and
   blocks for a `Response`, over blocking `std::io` rather than `shared::framing`: `nonstick` calls
   these synchronously from FFI, with no async context to `.await` in. `prompt` (echo-on) still
   returns `ConversationError`: the only secret held here is the lock password, and PAM treats an
   echo-on answer as displayable/loggable, so relaying it there would be the one new way this
   change could leak a password PAM itself never asked to see.
3. **Supervisor: one secret, answered to every prompt.** `exchange_messages` loops
   `read_json_frame`/`write_json_frame` until `Outcome`, answering each `Prompt` with the password
   `secure_submit(lock, authenticate)` already collected. One clone lives for the exchange,
   zeroized when the loop ends.

Not built: a UI for a second prompt. `LockState` and `secure_submit` still carry one password; a
module asking for a second answer gets `AuthFailed` when PAM rejects the reused one. No PAM module
on any system today asks for more than one prompt, so this lands the transport only.

ponytail: `response` in `exchange_messages` sits unzeroized if `PAM_EXCHANGE_TIMEOUT` cancels the
future mid-`.await`. Bounded by that timeout and by the worker's own process lifetime; upgrade by
giving `response` a drop guard if that gap needs closing too.

## 0242. `Debug` takes a verbosity, `-v`/`-vv`/`-vvv`-style

ADR-0229's `debug!` was one level: everything at it or nothing. A capability with both a
once-per-event line and a per-frame one had no way to keep the first under `MANTLE_LOG=debug` while
leaving the second for someone chasing that capability specifically.

1. **`Level::Debug(u8)`, not a fifth variant.** `Ord`'s derive already orders a variant's payload
   once the variant itself ties, so `Debug(1) < Debug(2) < Debug(3)` falls out for free and a
   threshold of `debug2` admits `Debug(1)` and `Debug(2)` the same way `warn` admits `error`.
   `MANTLE_LOG` spells it `debug`, `debug2`, `debug3` (`debug` is `Debug(1)`); a bare `debug` still
   admits only what it always did, so no existing filter changes meaning. 4 and up are rejected like
   a typo, same as any other unparseable item.
2. **`debug!(2; "...")`, not a second macro.** `;` rather than `,` before the message: `,` would make
   `debug!("a, b")` ambiguous, since a plain format string is itself a `literal` token macro_rules
   could just as well bind to the verbosity. `;` never appears as a bare token in a call whose first
   argument is a string literal, so the two arms never compete for the same input.
3. **The verbosity never reaches the line.** `name()` and `colour()` ignore the payload; every
   `Debug(n)` still prints `DEBUG`, padded the same as `ERROR`/`WARN `/`INFO `. It is a filter a
   caller sets, not something a reader of the log needs to see.

## 0243. `mantle -v` is quiet by default, one level per repeat

The engine's default was `MANTLE_LOG`'s own default, `Info`: every run printed unless a subsystem
was silenced by hand. Nothing distinguished "broke" from "happened", so a normal session's output
was mostly noise, and there was no lever short of editing `MANTLE_LOG` to ask for more.

1. **`-v`'s count indexes `verbosity_level`, an ordinal over [`Level`], (ADR-0242).** No `-v`:
   `Error` only. `-v`: `Info`, which admits `Warn` and `Error` too since a threshold always does
   (ADR-0229). `-vv`/`-vvv`: `Debug`'s own two further steps. `-vvvv` and past it holds at
   `Debug(3)` rather than refusing, the shape quickshell's own `-v`/`-vv` uses for `Info`/`Debug`
   (`src/launch/command.cpp`, checked for prior art): a fourth `-v` typed out of habit is not a
   mistake worth an error for.
2. **`shared::log::init` takes the count directly, not through `MANTLE_LOG`.** The Supervisor
   already has it parsed from its own argv; routing it through the environment first would need
   `set_var`, which every other mention of it in this codebase already flags as a process-wide,
   racy rewrite to avoid. `MANTLE_LOG`'s own bare default, if the user also set one, still wins:
   `verbosity_level`'s result seeds `default` and `MANTLE_LOG`'s parse loop runs on top of it
   unchanged.
3. **The Renderer takes no argv (`generation.rs`'s `spawn` passes none), so it learns the count
   through `MANTLE_VERBOSE`,** set on its spawn env exactly like `MANTLE_PROFILE` and only when
   `-v` was actually passed. Not a merge into `MANTLE_LOG` itself: that would need computing the
   Renderer's filter twice, once wrong, to build the string.

`-v` is refused outside `run`, alongside `--profile`: a `check` or `log` invocation has nothing
running long enough to make verbosity matter.

## 0244. A dirty signal pass narrows to the surfaces that read it, falling back to whole-scene on untracked writes or rollback

ADR-0044 decision 2 and ADR-0178 rejected per-surface dirty tracking because arbitrary Lua getters
could read untracked state, causing silent staleness. On shells with complex panels, typing into an
input field in a modal launcher dirtied every surface in the scene (22 surfaces, hundreds of nodes),
spending most of the frame relayouting and repainting unaffected surfaces.

1. **Per-cell read tracking with conservative whole-scene fallback.** Each reactive cell (`CellId`)
   records reading instances during its layout resolve (`ReadTracker`). Mutating a cell narrows
   re-resolve and repaint to those instances (`DirtyScope::Instances`). Untracked writes (resizes,
   session unlocks, explicit `dirty.mark()`) fall back to `DirtyScope::All`.
2. **Unread cell writes are clean.** A cell with no recorded readers in the scene owes no visual or
   protocol update and evaluates as `DirtyScope::Clean`, avoiding whole-scene relayouts from unused
   background capability pushes.
3. **Structural properties and computed memo hits attribute dependencies.** `hover` and `scroll`
   signals copied by `resolve_properties` explicitly attribute reads to the active instance.
   `Computed` memo hits in the same pass replay their constituent cell dependencies to the reading
   surface.
4. **Failure rollback resets tracker state.** If a narrowed pass fails admission or parsing, the
   prior scene tree is retained, the dirty flag is marked whole-scene (`all: true`), and
   `ReadTracker` is reset so the subsequent pass rebuilds all reader registrations cleanly without
   leaving retained surfaces permanently frozen.
5. **Session lock bypasses narrowing.** An active session lock forces whole-scene resolve so
   authentication surfaces are never starved of layout updates.

**Amends ADR-0044 decision 2 and ADR-0178.**

## 0245. A config's `log.*` prints at every level without `-v`

`print` output has no stamp or level, and `mantle log` leaves it uncoloured.
`log.error`/`warn`/`info`/`debug` write through `shared::log` as the `lua` subsystem.

1. **`-v` does not gate `lua`.** ADR-0243 quiets engine lines the config author never wrote. A
   `log.*` line is one they did write. `init` appends `lua=debug3` after `MANTLE_LOG`'s overrides,
   and `threshold` takes the first match, so `MANTLE_LOG=lua=warn` or `lua=off` still wins.
2. **Arguments join like `print`'s**, so a `print` becomes `log.info` unchanged.

**Amends ADR-0243 decision 1.**

## 0246. `monitor = "Active"` leaves a panel's output to the compositor

An OSD or notification belongs on the output in use. Only the compositor knows which one, and a
null output in `get_layer_surface` asks it. Quickshell's `screen: null` and LayerShellQt's
`wantsToBeOnActiveScreen` make the same request.

1. **`"Active"` passes a null output.** It yields one instance on the bare declared id, and none
   while no output exists. Hiding destroys the layer object (ADR-0088), so the compositor picks
   again at each show. A shown surface stays where it mapped. The name is Plasma's "active screen".
   The choice is compositor policy. KWin follows the last input and GNOME splits pointer from
   keyboard focus, so "Focused" would promise one policy.
2. **A function `child` is refused**, as on a window (ADR-0121). The Renderer builds the child
   before the compositor names the output. Quickshell, Plasma and GNOME all keep such content
   output-agnostic.
3. **Percentage sizes are refused.** Mantle resolves them against an output it does not know.
   The compositor sizes `"Fill"` with anchors, and the content sizes a measured axis, so both stay
   correct.
4. **`closed` re-shows instead of destroying.** KWin closes the surface when its output goes
   (`handleOutputRemoved`). A config never sees `closed` and still has the panel visible, so the
   Renderer drops the object and the next pass recreates it wherever the compositor picks. GNOME
   re-homes its UI the same way. The Renderer retries only a mapped surface, so one refused at
   creation does not loop.

Rejected: reading the focused output from `mantle.workspaces` and targeting its name. It needs a
workspaces backend and rebuilds a shown surface on every focus change.

**Amends ADR-0038 decision 3.**
Amended by #132 (decision 4): an `"active"` panel closed before its first configure is kept, not
dropped. Closed under the outputs it was built for, it is a refusal: no pass recreates it until the
next output event, so a pass every second does not rebuild it every second. Closed after an output
change, or once mapped, it is retried at once.

## 0247. `windows` lists every open toplevel, for taskbars, docks and alt-tab

niri and Hyprland already carry every window field over IPC. Every other compositor gets
`zwlr_foreign_toplevel_management_v1`, the protocol built for exactly this, free on any
wlroots-based compositor.

1. niri and Hyprland speak their existing IPC; everything else speaks
   `zwlr_foreign_toplevel_management_v1` on its own connection, hand-dispatched like `idle`.
   `ext-foreign-toplevel-list-v1` is not bound anywhere; it adds no field neither path already has.
2. niri and Hyprland windows come from the same event stream `workspaces` already opens, not a
   second connection: the third consumer ADR-0056 decision 2 said would justify sharing.
3. `id` is opaque and backend-shaped: niri's decimal id, Hyprland's client address as given, the
   protocol connection's own creation-order counter. Compare it and pass it back; never parse it.
4. A field is absent, not fabricated, wherever a backend cannot report it: `workspace_id`,
   `output`, `floating`, `fullscreen`, `minimized`, `maximized`. Windows are ordered by workspace,
   then each backend's own order.
5. `focus`/`close` work on every backend. Hyprland only toggles fullscreen and maximize, so
   `set_*` writes only on a real change; the protocol path sets them directly. niri reports no
   fullscreen state, so a blind toggle could undo the request and niri ignores `set_fullscreen`.
   Only the protocol path can minimize.
6. No test-only backend-forcing switch. The protocol path gets a live test later; every reducer is
   unit-tested against inline fixtures instead.

Rejected: `ext-foreign-toplevel-list-v1` as a join layer; a typed numeric `id` (Hyprland's address
does not fit `u64`).

Deferred: joining a window to its live capture on the protocol path.

**Amends ADR-0056 decision 2 and ADR-0117 decision 2.**

Amendment, ADR-0433: sway and mango ids carry the capture id after a colon; the generic counter is `wlr3:`.

Amendment: Hyprland's fullscreen dispatcher takes an explicit `set` or `unset`, so item 5's
write-only-on-a-change holds for mango alone, which reads the live state before it toggles.

## 0248. `capture` is a node, a live preview of one output through screencopy

Quickshell's `ScreencopyView` renders a compositor screencopy stream into an item. This is the same
shape as ADR-0055's wallpaper: rendering output, not platform state a config subscribes to, so it is
a node next to `image`, not a capability.

1. **Protocol priority: ext-image-copy-capture-v1 + ext-image-capture-source-v1 first,
   zwlr_screencopy_manager_v1 fallback.** Hyprland has not shipped the ext protocol; niri, sway and
   labwc have. Both hand-dispatched, like ADR-0009's text-input-v3.
2. **shm only.** The client allocates the buffer and uploads through the GIF replay path's
   `create_image`/`update_image`. Measured on Hyprland, a live 3440x1440 capture shown on the
   output it captures costs 64% of a core at 55 fps; hidden, 0.5%.
3. **One frame in flight per source, with a failure backoff.** `live` requests the next frame only
   after the previous `ready`/`failed`; `Failed` stops retrying and warns once instead, resuming
   when the output list changes, which is what an unplug/replug does. One shm buffer per source,
   reused across frames, not a double-buffer swapchain.
4. **A source absent from a paint's capture nodes is torn down, not paused.** Unmapped, hidden, or
   removed all read the same way, through the paint pin set `ImageCache::trim` already walks. A
   reshow is a fresh capture; ponytail: this blinks a `live = false` node that had already captured.
5. **Only the damaged rows upload.** A first frame, a resize, or no damage reported uploads the
   whole buffer; otherwise only the band the reported rects span, merged to one rect past 16.
6. **Sized by the texture budget `ImageCache` trims idle textures to, counted over captures
   only.** `ImageCache` never refuses a visible texture, so its resident bytes cannot gate a
   capture either; counting them refused every capture once a full-output wallpaper was resident.
   An empty pool admits any size, and nothing evicts one capture to make room for another.
7. **`output` resolves like `panel.monitor`'s spelling**, as an ordinary property since a capture
   may rebind at runtime. An unmatched name warns once and draws nothing.
8. **No intrinsic size.** Like `image`, a box-less capture lays out at 0x0 and draws nothing; not
   worth adding, since a config already has to size an `image` the same way.

Deferred: window capture by ADR-0247's window `id`.

Amendment, ADR-0298: exact Hyprland window IDs now select ext capture sources; windows preserve
alpha and remain stopped after closure or failure.

Rejected: building this as a capability. Rendering output is what `image` already is; a
`Capability`'s payload is platform state, not a stream of pixels.

**Amendment: dmabuf zero-copy, phase 2 of decision 2.**

1. The client allocates with `gbm` on the render node EGL's own device query names, using the
   format and modifier the compositor offers intersected with what EGL can import. The
   compositor's advertised device (ext-image-copy-capture names one; wlr-screencopy does not) is
   not compared: the protocol leaves the node type unspecified, so a primary `cardN` node for the
   same GPU as our render node is a false mismatch. Modifiers come from EGL's own query for each
   fourcc offered; a real import failure (decision 4), not a device check, is what falls back.
2. Import is `eglCreateImage(EGL_LINUX_DMA_BUF_EXT)` + `glEGLImageTargetTexture2DOES` onto
   `GL_TEXTURE_2D`, wrapped with femtovg's native-texture import. EGL maps the fourcc's byte
   order itself, so only alpha is swizzled to one. The swapchain slot owns its texture, and the
   capture cache never frees it; the GL texture is deleted explicitly when a discarded buffer is
   freed, since a native-texture femtovg image only releases its own bookkeeping. Measured on
   Hyprland against the same self-capturing 3440x1440 test: 21% of a core at 96 fps, down from 64%
   at 55 fps on shm.
3. Double-buffered per source: the compositor writes into one slot while the other's texture is
   drawn, reused across frames while size, format and modifier match.
4. Any failure (no shared format, gbm alloc, EGL import) falls back to shm for that source, warned
   once, permanent until the source is recreated for a new `output`. No env escape hatch. The shm
   fallback negotiates from the compositor's cached shm offer rather than waiting for a fresh
   `Done`, since a steady output never sends one again.
5. Charged against the same texture budget as the shm path (the main list's decision 6). Damage no longer matters for upload with no CPU copy to bound; the shm damage path is unchanged.
6. A `Done` that arrives on an ext session while a frame is still outstanding is deferred to
   `Ready`/`Failed` rather than acted on immediately: creating a second frame before the first
   completes is the protocol's `duplicate_frame` error, and swapping the attached buffer under an
   outstanding frame would corrupt the copy in progress.

ponytail: a live source's next request, issued straight from `Ready`, has no frame-callback
pacing of its own; it runs as fast as the compositor answers. Upgrade path if that ever floods a
slow output: gate it behind `wl_surface::frame` the way an ordinary repaint already is.

Amendment (#65): dma-buf `wl_buffer`s are imported with `zwp_linux_buffer_params_v1.create`, not
`create_immed`, whose rejection may be the fatal `invalid_wl_buffer` protocol error that killed the
connection on every start. A pending allocation keeps the back slot with no `wl_buffer`; `created`
completes it, and `failed` falls the source back to shm as in decision 4. While pending, ext skips
the frame and requests it on the answer; wlr copies that frame through shm. Rejected: a roundtrip
inside dispatch, which the event loop cannot re-enter. ponytail: a wlr offer with no shm fails the
source while an allocation is pending (Hyprland, niri and Pinnacle all offer shm); upgrade: skip and
re-request as ext does.

Amendment: a picture at the shown size. Replaces main decision 6 and dma-buf amendment decisions 3 and 5.

1. Each frame is averaged into a texture of the size it is shown at. From half the source's area up, the
   frame itself is drawn, from two dma-bufs as before.
2. A smaller capture keeps one full-size buffer, stills included, and reads it again when its shown size
   changes.
3. That buffer is never read while lent out. The next request waits for the paint and a GL fence. If an
   unchanged source holds it 50 ms after a resize, the frame is destroyed and the buffer read after
   `wl_display.sync`. A new session would not do: wlroots gives an unchanged window's second session no
   frame.
4. Captures have no texture budget. Memory goes when a capture hides, ends or is paused by the lock.
5. shm also takes BGR888, the only format sway's GLES renderer offers on NVIDIA.
6. A paint that draws a live capture asks for a frame callback, so all that lands in one refresh shares
   the next paint. Twelve at 60 fps had repainted their surface about 730 times a second.

`desktop` shader inputs keep their full-size read.

Amendment: a live output whose frame the compositor fails asks again after 1 s, replacing decision 3's
wait for an output change. A screen that is off fails every frame, and wlroots sends no output event
when it comes back. A changed desktop read also waits for the paint that shows it, so a surface
the compositor sends no frame callback stops capturing.

Amendment: decision 5 holds for ext alone; a wlr frame uploads whole. wlroots reports the output's damage,
not offset to a `region`, and since the last frame of any of this client's captures of that output, so a
region preview froze or refreshed the wrong part. Costs a full upload per wlr shm frame. Two live captures of
one wlroots output still share that damage, so the second can stay one change behind until the output changes
again.

## 0249. `palette.quantize` extracts dominant colours in the Renderer

Quickshell's `ColorQuantizer` parity, for theming from a wallpaper or album art.

1. A Renderer-local Lua function, not a capability. A palette is one value derived from a path the
   config already has, with nothing to supervise.
2. `path` is a local raster file. Nothing in the engine fetches a URL to decode.
3. Hand-written median cut, not `color_quant`. NeuQuant is stochastic and takes a sample fraction,
   not a `depth`. A bucket of one colour stays whole, so a plain image returns fewer colours
   instead of duplicates.
4. A freedesktop thumbnail already covering `rescale` replaces the source decode (ADR-0122).
   Nothing new is written to the thumbnail cache.
5. `depth` defaults to 3 and allows 0 to 8; outside that is a config error. `rescale` defaults to
   128, the "normal" thumbnail edge, so the default reads a cached thumbnail.
6. Each swatch is `{ color, share }`, most common first. `color` is `#RRGGBB` and fits any
   `Color`; `share` lets a config score accents itself, as Material's population-times-chroma
   score does, without the engine choosing a theming policy.
7. One thread per call, not the image pool. The pool's jobs are texture uploads. The decode goes
   uncounted against its `Budget`, accepted until measured.
8. `:cancel()` drops the callback; the decode finishes and its result is discarded.

Rejected: computing it in the Supervisor, which has no raster decoder and would need the pixels
sent over the socket. Material's HCT scoring in the engine, which bakes one theming opinion into a
second algorithm while `share` already lets a config score.

Amendment: `path` may also be an SVG, and `{ icon = names }` looks an app icon up in the icon theme.

## 0250. `updates` checks the AUR natively and installs through the helper it finds

The AUR check is the same for every helper: foreign packages against the AUR web API. Only the
install differs, and paru and yay share its argv except for how each turns off the sudo loop.

1. **Opt-in.** `configure { aur = true }`. The check posts every foreign package name to
   aur.archlinux.org, so nothing leaves the machine without it.
2. **Helper detected once at start, paru before yay**, like `package_manager` (ADR-0134 decision 2).
   `aur_helper` publishes it.
3. **The check stays native, in the check worker.** Foreign means installed and in no freshly
   synced repo. One `curl` POST asks `rpc/v5/info`, since pacman depends on `curl`. `vercmp`
   compares. Names nobody asked for are dropped.
4. **Install is `<helper> -Syu --noconfirm --sudo pkexec` as the user, stdin closed.** One run
   upgrades repo and AUR packages together. `makepkg` refuses root, so the helper elevates itself
   through Mantle's polkit agent. `--noconfirm` also skips PKGBUILD review in both helpers; that
   is what `aur = true` accepts. The sudo loop is forced off (`--nosudoloop`, yay's
   `--sudoloop=false`): pkexec has no `-v`, and yay retries a failed `-v` forever. A helper calls
   pkexec once per root step, so `packaging/polkit-1/rules.d/50-mantle-pacman.rules` keeps the
   approval for pacman ~5 min (`auth_admin_keep`), scoped to the calling helper process.
5. **`aur_error` is separate from `check_error`.** An AUR outage keeps the repo list fresh.
   `aur = true` with no helper sets it at `configure`, checks repos only, and installs with pacman,
   so one config works on a machine without a helper.
6. **`repository` names each candidate's source**: the sync db name, or `"aur"`. dnf and apt have
   repos too.

Rejected: the helper's own `-Qua` for the check, which needs a helper just to look; rejecting
`configure` without a helper, which drops the whole schedule; a config-supplied install argv, until
a helper needs different flags.

ponytail: two helpers, detected once. Another helper is one `HELPERS` entry; a helper installed
mid-session needs a Supervisor restart.

**Amends ADR-0034 and ADR-0134.**

Amendment, ADR-0436: the rule file is now `50-mantle.rules`. With it installed, the helper runs in a system unit and `systemd-run` replaces `pkexec` for its root steps.

## 0251. A run without `-v` logs failures and the shell's lifecycle

1. **The default is `Notice`, between `Warn` and `Info`.** `notice!` marks start, reload, respawn, and stop.
2. **`Info` is a state change.** Capability setup is `Debug`. `Debug(3)` folds into `Debug(2)`.
3. **A config's `log.*` writes as `config`.** As `lua`, it shared a name with `renderer::lua::*`.

**Amends ADR-0243 and ADR-0245.**

## 0252. `by_app_id` maps each key to an index into `entries`

1. **Each key holds the entry's 1-based position in `entries`.** Lua reads
   `entries[by_app_id[app_id]]`. The value is a Lua index, not a JSON one, so no caller converts.
2. **One summary per app on the wire.** Repeated summaries sent each app up to five times and made
   `applications` the largest snapshot.

**Amends ADR-0061 decision 2.**

## 0253. `shader` is a leaf node running a config fragment shader with no input textures

ADR-0184 rejected a shader over an arbitrary subtree for three costs: offscreen targets, clip
interaction and undefined inputs. A leaf with no inputs pays none of them. It draws one quad into
the current target through the ADR-0184 stage, under the same scissor and `draw_clipped` offscreen
an `image` transition already uses, and its inputs are `u_size`, `u_progress` and `params`.

1. **`shader { source, progress, params }`.** `source` is absolute, as `transition.shader` is. No
   intrinsic size.
2. **The prelude splits.** A `shader` node compiles without the samplers, `mantle_from`/`mantle_to`
   and the rects. Programs are keyed by path and that flag, so one file can serve both.
3. **`progress` is a top-level, paint-only property.** `animate` tweens or springs it on the render
   thread with no Lua and no relayout; the changed `Draw::Shader` damages only the node's box. Its
   range is ±8192 so a spring can overshoot.
4. **`params` take a number or a list of 2-4**, bound as `float` or `vec2`-`vec4` by the compiled
   uniform's type. Transition `params` gain the same. Other lengths fail the pass. A count that
   differs from the uniform's is padded or truncated and logged once per revision, not failed:
   only the draw knows the uniform.
5. **A failed build draws nothing.** There is no dissolve to fall back to.
6. **An edited `.frag` reaches the screen.** The Watcher counts `.frag` as a config file, so a save
   runs an in-place reload, and `Draw::Shader` carries the file's version, so that reload's list
   differs and the stage recompiles. Without the version the list compares equal and the paint is
   skipped (ADR-0063).
7. **No engine shadow.** The config draws its own SDF shadow inside the shader.
8. **No input region.** Its alpha is only known on the GPU, so the box claims no input; a config
   adds a `button` or `rect` for a hit area.

Still rejected: a shader over an arbitrary subtree, or as a persistent filter. Amended by ADR-0336:
`effect.shader` runs one over a node's painted subtree.

**Amends ADR-0184 decisions 4, 5 and 7 and the rejected shader node, and ADR-0047 decision 3.**

## 0254. `shadow_*` and `content_blur` filter a node's own painted subtree

Qt `MultiEffect`'s shadow and blur, as far as femtovg 0.27 delivers them.

1. **Five flat properties, every kind.** `shadow_color` (default `#000000`, Qt's), `shadow_blur`
   (CSS `box-shadow` radius, sigma is half), `shadow_offset` (`{ x, y }`), `shadow_spread`, and
   `content_blur` (CSS `filter: blur()` sigma), all logical pixels. Flat because `animate` tweens a
   number, a colour or an `{ x, y }` table, never a mixed table. All five are paint-only ticks.
   A shadow exists once blur, offset or spread is non-zero.
2. **Two paths, chosen in `build_node`.**

   | Path | Taken by | Cost per frame, 400x300 box |
   | :--- | :--- | :--- |
   | `Draw::Shadow`: one `Paint::box_gradient` quad under the fill | an opaque colour-filled box, unscooped, unmasked, with no `content_blur` | +0 ms |
   | `Draw::Layer`: subtree to a pooled offscreen, shadow blurred then recoloured by `SourceIn`, composited under it | everything else | +0.11 ms sharp, +0.76 ms at `shadow_blur = 16`, +0.73 ms at `content_blur = 8` |

   Measured headless on Mesa Iris, 800x600 target, 100 frames each. An opaque box's silhouette is
   its own shape, so the gradient is exact there, except for children poking past a rounded corner
   without `clip = "Rounded"`.
3. **Not femtovg's canvas shadow (`set_shadow_*`).** It allocates and deletes two textures per
   shadowed fill per frame; the layer draws from `TextPainter`'s pool (ADR-0217). Not its colour
   matrix for the recolour: each filter pass flips the texture, and the matrix is one pass.
4. **femtovg's limits stand.** Its blur clamps sigma at 8 physical pixels and samples 3 sigma, so
   no blur reaches past 24. `content_blur` is exact to sigma 8, a layer's `shadow_blur` to 16. The
   gradient fades linearly across 3 sigma centred on the spread edge: within 14/255 of the layer's
   Gaussian on the same box, where matching the Gaussian's slope (2.5 sigma) is off by 22. Its
   radius is clamped to half the spread box, and a square box's stays square, as in CSS. Each
   `filter_image` allocates and frees one intermediate texture.
5. **Spread is CSS's on a box, Qt's `shadowScale` elsewhere.** femtovg has no dilation, so the layer
   scales the shadow about the box's centre until the box has grown by `spread` a side.
6. **Opacity is not applied twice.** The gradient's colour fades with the node; a layer's shadow is
   cast by already-faded pixels.
7. **A command's clip covers its effect's reach**, the parent's clip intersected with it, so
   `damage_since` repaints where a shadow was and where it lands. A box just outside its parent
   still casts the shadow reaching in, and a layer also covers its commands' own bounds, so a
   scaled child keeps its overflow. Like any paint, the effect stops at the parent's box.
8. **A raw-GL quad inside a layer works as inside `clip = "Rounded"`**: `offscreen` hands `run` the
   target's own `Frame`, and the quad flushes femtovg before drawing (ADR-0184, ADR-0253). A mask
   (ADR-0255) applies inside the layer, so the shadow is cast by what the mask keeps.

Rejected: a nested `shadow = { ... }` table, which `animate` cannot tween; downsampling for sigma
above 8, until a consumer needs a wider blur; rounding scratch sizes to 32 px buckets, since a
layer whose blur changes every frame measured 0.643 ms a frame against 0.652 ms static (headless
Iris, best of 7 x 100 frames), so exact-size pool misses cost nothing measurable.

ponytail: the pool matches exact sizes, so a tweening blur, offset or spread reallocates its layer
every frame. Upgrade path is ADR-0217's size classes, once a driver shows the cost. Superseded by
ADR-0370, which measured that cost; a fractional offset or a spread keeps its cast exact.

**Amends the roadmap's Drawing and shader rows.**

## 0255. Gradients fill a box, and a `mask` multiplies a subtree's alpha in the clip's offscreen

femtovg 0.27 draws linear, elliptical and conic gradients with any number of stops, and
`CompositeOperation::DestinationIn` (`Zero, SrcAlpha`) multiplies every channel of a target by a
paint's alpha. On a premultiplied target that product is still premultiplied, so ADR-0079's offscreen
takes a mask as one more fill before it is composited.

1. **One gradient table for `background` and `mask`.** `{ gradient = "Linear"|"Radial"|"Conic",
   angle?, stops = { { position, colour }, ... } }`, with CSS's geometry: `angle` clockwise from the
   top, `180` for linear and `0` for conic by default; the linear line spans the box's projection so
   its corners take the end stops; radial reaches the edge midpoints. Two or more stops, ascending
   within `[0, 1]`: femtovg's 256-texel stop ramp stops at a position past `1` and draws nothing
   between two that run backwards.
2. **`mask` is a gradient or an image `source`, with `invert`.** Qt's `OpacityMask` and
   `MultiEffect`'s mask. The image is stretched over the box, as Qt scales `maskSource`, and read
   through `ImageCache` in the frame; the list pins it like an `image`. `invert` is
   `DestinationOut`.
3. **The mask covers the node's own fill and border, not only its children**, as `OpacityMask`
   covers its item. The group is the node's box, so a mask clips to it, or to `radius` under
   `clip = "Rounded"`. A leaf with a mask still groups.
4. **The mask fill covers the whole target, unantialiased.** A pixel it misses keeps its alpha.
5. **Opacity fades each stop**, the way it fades a colour (ADR-0063).
6. **A gradient snaps under `animate`.** A tween table with any key besides its edges or axes is
   another shape; read as edges, a gradient wrote `{ top = 0, ... }` back and failed the pass.
7. **A missing mask image leaves the subtree unmasked**, as a failed offscreen allocation does.

A raw-GL quad drawn into the offscreen (ADR-0184, and a `shader` node's) is masked too: the stage
flushes femtovg before drawing, and the mask fill is recorded after it. The quad must write
premultiplied alpha, which it already must.

Skipped: another node as the mask (Qt's `maskSource: item`). femtovg can do it with a second pooled
target, but the scene cannot: a mask subtree would need layout, reconciliation and hit-test
exclusion outside the child list. An SVG `source` covers static shapes. `MultiEffect`'s mask
thresholds and spread need a shader over the target, which femtovg's composite operations cannot
express. femtovg's feathered box gradient takes two colours and no stops; two nested linear masks
fade all four edges until a component needs it in one.

ponytail: hit-testing and `blur` regions (ADR-0195) ignore the mask, as they ignore a rounded
clip's arc, so `blur = true` under an edge fade blurs the whole box. Upgrade path: a region per
opaque band, which a gradient's stops give and an image's alpha does not.

ponytail: a masked box's border is drawn in the offscreen, so its antialiased outer fringe is
attenuated a second time by the antialiased composite through the box's path, so that pixel row is
lighter than an unmasked border's. Upgrade path: composite unantialiased when `radius` is `0` and the box is pixel-aligned.

**Amends ADR-0079** (a mask needs no second target, and a masked leaf still groups) **and the roadmap's Drawing row.** The
"shaders over an arbitrary subtree" won't-do row stands: a mask is a composite operation, not a shader.

Amendment, ADR-0297: a direct child subtree can supply mask alpha through a second pooled target.

## 0256. `backdrop_blur` blurs what the surface already painted under a box

CSS `backdrop-filter: blur()`, Qt's frosted glass. `blur` (ADR-0195) asks the compositor and sees the
desktop behind the surface; `backdrop_blur` sees only the surface's own pixels, so a pill over a
wallpaper `image` frosts it while its text and border stay sharp.

1. **A box property, a number.** Sigma in logical pixels, default `0`, on `BOX_PROPERTIES` because
   `radius` and `corner_shape` are its shape. A paint-only tick, range `[0, 8192]`. It rides
   `Effect` beside `content_blur`.
2. **`Draw::Backdrop` precedes the node's own commands**, outside the offscreen its shadow,
   `content_blur` or `mask` opens: that target holds nothing to read yet. Under a `scale`, `rotate` or
   `translate` it is inside the node's `Transformed` group.
3. **Read with raw GL.** femtovg 0.27 cannot read a target. The walk flushes femtovg, as the shader
   stage does (ADR-0184), which leaves the current target bound, then `glCopyTexSubImage2D`s the
   command's clip (the box padded 3 sigma, cut to the parent's clip) under the canvas transform,
   cut to the target, into a pooled `FLIP_Y` scratch. A glass at a scroll viewport's edge reads
   nothing past it. GL rows run bottom-up in the screen and in a `FLIP_Y` target alike, so the read
   is at `height - y1` of whichever is bound: the screen or a rounded clip's, mask's or layer's
   offscreen. The copy is blurred by `content_blur`'s `filter_image` and filled through `box_path`,
   its image paint mapped back through the inverse canvas transform, so a moved box shows what is
   under it now.
4. **Erase, then add.** `DestinationOut` at the node's opacity, then `Lighter`: a lerp from the
   backdrop to its blur, antialiased edge included. Source-over shows a translucent backdrop's sharp
   pixels through the blur, and erasing then compositing over thins an opaque ground to 75% alpha at
   half opacity.
5. **A `mask`, shadow or `content_blur` offscreen is a backdrop root**, as CSS's `mask` and
   `filter` are: a glass inside sees what that ancestor drew into it. A `clip = "Rounded"` is not,
   as `overflow: hidden` is not: when its subtree holds a glass and it has no mask, its offscreen
   starts as a copy of the parent target under the group, and composites back erase-then-add, so a
   translucent ground is not applied twice. That costs one more copy, the table's copy-only column.
6. **Invariant: a repainted backdrop's whole read area is drawn fresh this frame.**
   `glCopyTexSubImage2D` ignores the scissor, so a read reaching stale pixels shows last frame's
   frost and text in this one. `expand_backdrops` adds each backdrop's read area, mapped through its
   enclosing matrices, whenever the damage meets it, and repeats until nothing is added. A GIF or
   `shader` animating under a pill repaints the pill, and a glass repainting reaches every glass
   whose read it covers. `damage_since` applies it, and so must a partial repaint's final region.
   At opacity 0 there is no backdrop to read.
7. **Cost.** Headless, 800x600 target, best of 7 x 100 frames with `glFinish`, a `#ffffff33` box
   with text over a striped gradient, added to the same box without the property:

   | Box | Copy only | sigma 2 | sigma 8 |
   | :--- | :--- | :--- | :--- |
   | 200x50 pill | +0.05 ms / +0.29 ms | +0.52 ms / +0.87 ms | +0.69 ms / +2.30 ms |
   | 400x300 panel | +0.03 ms / +0.51 ms | +0.89 ms / +1.81 ms | +0.78 ms / +4.97 ms |

   RTX 3080 (proprietary driver) / Mesa llvmpipe. The blur dominates: `filter_image` allocates a
   texture and a framebuffer per call (ADR-0254 decision 4).
8. **Every flush queues a zero-area fill for the next.** femtovg 0.27 opens each flush on program 0
   without setting that program's view, and any offscreen of another size leaves that view at its
   own size, so the next frame's gradient ground drew off by up to 106 of 255. The fill switches
   programs, which sets the view, and has no area, so it writes no pixel outside a partial update's
   damage. `layout::paint::flush` replaces every `Canvas::flush` the walk and the shader stage make.

Rejected: `glBlitFramebuffer`, which needs femtovg's private framebuffer for an offscreen; a CPU
readback, a pipeline stall every frame; drawing everything under the node to a second target, which
paints it twice.

ponytail: a node's own `mask` does not fade its backdrop, drawn outside that mask's offscreen. Upgrade
path: copy the backdrop before opening the offscreen and draw it first inside it.

ponytail: the scratch pool matches exact sizes (ADR-0254), so a frosted box tweening its size or
sliding off the target's edge reallocates its copy every frame. Superseded by ADR-0370.

**Amends ADR-0254** (`Effect` carries `backdrop_blur`, and its decision 4 limits apply) **and the
roadmap's Drawing row.**

## 0257. `clip = "None"` lets a wrapper leave its children uncut

Every node cut its children to its box, so a content-sized wrapper cut its child's shadow to the
child's own rectangle. CSS and Qt let ink overflow unless the parent opts in to clipping.

1. **An opt-out, not a new default.** `clip = "None"` hands children the parent's clip. The default
   stays `"Box"`: flipping it would change what every existing surface cuts and damages.
   Superseded by ADR-0328: the default is now `"none"` outside scroll viewports and surfaces.
2. **Paint, hit testing and blur regions agree.** A child painted past an unclipped parent is hit
   there, with the parent on its path, and its `blur` region is not cut to the parent either.
3. **A `mask` still cuts to the box**, because the mask is composited through the box's shape.

**Amends ADR-0079.**

## 0258. A frame repaints only what its back buffer lacks, and an unchanged layer is not redrawn

A looping 298x150 `shader` on a 1420x560 panel cost 1.8 ms of CPU a frame at 165 Hz, 76% of it in
femtovg's `flush`. Every frame cleared the buffer and re-ran every command and offscreen; only the
swap was told the damage (ADR-0063 amendment).

1. **Buffer age picks the regions.** `EGL_BUFFER_AGE_EXT` says how many frames old the back
   buffer is. Each surface keeps the damage rects of its last 3 presented frames. The regions are
   this frame's rects and the `age - 1` frames' before them, merged wherever a pair's union covers
   under 1.5x their summed area, overlaps always, then cheapest first down to 4. Age 0, an age past
   4, a resize, a rebind, or a whole-surface frame in that window repaints everything. Where the
   display has `EGL_KHR_partial_update`, `eglSetDamageRegionKHR` gets the regions after the age
   query: its spec keeps the whole buffer only alongside `EGL_EXT_buffer_age`, and a tiling GPU
   then reloads only the rest.
2. **`execute` clears and scissors each region**, cut to the target. It clears colour and stencil
   inside it, cuts every scissor to it, the shader stage's GL scissor included, and skips a
   command outside it. Outside, a reused buffer's stencil is undefined, and femtovg's scissor
   zeroes a fill's colour there. All regions share one flush.
3. **A transformed group and a glass's read draw whole.** A transform's scissors follow its
   matrix, and `glCopyTexSubImage2D` ignores the scissor (ADR-0256). So `repaint_region` grows a
   region over every transformed group and every backdrop read area it touches, to a fixpoint,
   walking into rounded clips; `expand_backdrops` supplies the reads.
4. **A rounded clip draws in part; a layer's offscreen draws whole.** A clip's offscreen draws the
   region alone and composites through it. A blur or shadow reads past any edge, so a layer renders
   its whole offscreen and only its composite is cut.
5. **Damage is one rect per changed command, and looks inside a rounded clip** whose rect, clip,
   radius and mask match: it composites pixel for pixel. A change with nothing in view damages
   nothing, and the surface commits without a buffer, as an unchanged list does.
6. **A textured draw adds damage only on a paint its surface owes** (ADR-0182, ADR-0233): only
   then has a decode, capture or GIF frame moved its texture. A paint the surface did not owe
   keeps its animated image's deadline, since the regions may have skipped the image.
7. **An unchanged layer composites what it last finished.** `TextPainter` keeps a layer's shadow
   and content images, keyed by surface and the whole `Draw::Layer` command. Each paint frees that
   surface's layers its list no longer holds, and keeps those it holds however long the regions
   skip them. A gone surface's layers go after 1000 paints of the others; all of them past 64 MiB,
   least recently held first. Never kept: a layer drawing a `volatile` draw, whose pixels change
   under an unchanged command; one holding a glass, which reads under its box; one whose shadow
   or blur a full pool refused.

CPU ms per frame, GPU finish in brackets. Headless Mesa Iris, 400 frames: a 1420x560 rounded root
holding 12 rounded cells, 8 text lines, a blurred shadowed card and a looping 298x150 shader.

| Case | Before | After |
| :--- | :--- | :--- |
| Steady animation, age 1 | 2.1 (2.3) | 0.09 (0.20) |
| The card within the shader's damage | 2.1 (2.3) | 0.09 (0.20) |
| Plus a text changing at the far end | 2.1 (2.3) | 0.14 (0.30); one bounding rect: 0.72 (0.98) |
| Whole repaint: age 0, resize | 2.1 (2.3) | 0.75 (1.00) |
| The shader inside a blurred root | 3.1 (3.2) | 3.1 (3.2) |

A rounded clip holding a glass seeds its offscreen from the parent's whole clip. Outside the
region those pixels are stale but never composited, and the glass reads only its own area, which
point 3 keeps inside the region. A glass is not `volatile`: `expand_backdrops` covers its damage,
and always damaging it would only widen every region.

Rejected: keeping rounded clips' offscreens, since they already draw only the region and a whole
repaint is rare.

ponytail: a layer whose subtree changes redraws its whole offscreen, so a child animating under
`content_blur` gains nothing. Upgrade path: keep the offscreen and redraw the damage grown by the
blur's reach.

**Amends ADR-0063** (the clear and the draw follow the damage, not only the swap) **and ADR-0254**
(a static layer allocates and filters nothing per frame).

## 0259. `z` orders siblings for paint and hit testing, not for layout or focus

Overlapping siblings stacked in declaration order only, so a config reordered `children` to raise
one, which also moved it in the flow and in focus order. QML `z` and CSS `z-index` separate the two.

1. **Within the parent only.** Siblings paint in ascending `z`; a stable sort keeps declaration
   order among equals. A parent paints below all its children, so a negative `z` sinks a child
   under its siblings, never under its parent. A leaving node keeps its `z` and sorts after equals.
2. **One sorted view.** `ResolvedNode::painted_children` feeds `paint::build_node` and
   `hit::descend`, which asks children topmost first, so hover, the cursor, `link_under` and
   `on_wheel`, which follow `hit_path`, follow `z` too. The tree keeps declaration order, so layout,
   `list` generation, reconciliation by `id`, `geometry`, focus order, and the input and blur
   regions, which are unions, are unchanged.
3. **Groups inherit the order.** Rounded clips, masks and layers wrap the sorted children. A
   `backdrop_blur` reads what the list has drawn before it, which is the new order.
4. **Damage needs no rule.** A swap changes the display list, and `damage_since` covers the old and
   new bounds of the reordered commands. A `z` change runs the ordinary pass, like any signal; the
   solver ignores `z`, so no rect moves.
5. **`animate = { z = ... }` is refused.** An order has no halfway state, so a tween would reorder
   at an arbitrary frame.

## 0260. `shadow_mode` casts a box's shadow from its shape, knocked out under it

A translucent box took ADR-0254's layer, so its label cast a second label and the shadow showed
through a glass body. Glass wants CSS `box-shadow`, not `drop-shadow`.

1. **`shadow_mode = "Box" | "Content"`, a box property.** `"Box"`, the default: the box's shape
   (`radius`, spread per CSS), whatever its `background` alpha, `mask` or children. `"Content"`:
   ADR-0254 unchanged. Other kinds cast their content and refuse the key as an unknown property.
2. **Paths.**

   | Box | Round | Scoop |
   | :--- | :--- | :--- |
   | Opaque: colour fill, no `mask`, no `content_blur`, opacity 1 | `Draw::Shadow`, either mode | `Draw::Layer`, either mode |
   | Anything else, `"Box"` | `Draw::Shadow` with `knockout` | silhouette `Draw::Layer`, knocked out |
   | Anything else, `"Content"` | `Draw::Layer` | `Draw::Layer` |

   An opaque box draws the same list in either mode, so it renders as before. A fading card is
   not opaque: its body would show the shadow.
3. **The knockout is one path**: the gradient's quad with the box's `box_path` as a `Solidity::Hole`
   contour. One stencil fill, no target; the hole is antialiased separately from the fill, a
   sub-pixel seam on arcs. Skipped when the fill covers the box, since that seam lightens the rim.
4. **A scoop casts through a layer.** `box_gradient` has no concave corner, and a square gradient
   under a scoop fills its notches. `Draw::Layer`'s `silhouette` holds one opaque `Draw::Box` and
   composites only the cast, through the knocked-out path scissored to the cast, so the box's own
   notches show the shadow under them.
5. **Never in the body's layer.** Under `content_blur` the gradient draws before the blurred
   layer, unblurred, and the layer's bounds are the blur's alone.
6. **After the backdrop.** CSS's backdrop is what precedes the element, and the element's shadow
   is part of it. `Draw::Backdrop` reads first, so a glass's blur never pulls in its own shadow;
   the knockout keeps the shadow off the body. With the order swapped, the frosted-pill test fails.
7. **Spread sharpens a small radius as CSS does**: below the spread, the added radius is
   `spread * (1 + (radius / spread - 1)^3)`.

Cost: a 400x300 translucent box at `shadow_blur = 16` measures within noise of no shadow, with no offscreen.

Rejected: a square gradient under a scoop, which darkens its notches; a scissor or composite
operation for the knockout, which cannot follow `radius` on the target without an offscreen.

**Amends ADR-0254** (decision 2's paths and decision 6: a box shadow fades with the node).

## 0261. A transform tween ticks paint-only

A `translate` and `scale` loop at 166 Hz cost 1.40 ms of `tick` a frame, 44% of a 3.2 ms frame:
transforms stayed off the paint-only list because moving one moves what the pointer hits, and
the whole surface relaid out every frame to rebuild its input region.

1. **`translate`, `scale`, `rotate` and `origin` are paint-only.** The tick re-parses the node's
   `transform` beside its opacity, effect and paint. No rect moves, so `geometry` writes nothing.
2. **Hover follows the tick.** `refresh_hover_after_layout` runs after every tick, so a box moving
   under a still pointer updates its `hover` signals; `on_hover` still follows only the pointer
   (ADR-0112).

3. **An unchanged input region is not resent.** A moving box would otherwise send a region every
   frame. The last one sent is kept per surface, forgotten with the role object, as the blur
   region's already was.

Paint-only 1.0 µs against 53 µs relayout; regions 1.3 µs.

**Amends ADR-0145** (decision 3: a transform tween skips the relayout) **and ADR-0149** (the
transform re-derives on the paint-only tick).

## 0262. The engine blurs with its own separable Gaussian into pooled targets, at any sigma

Three blurs a frame at sigma 6 cost 19% of a core at 166 Hz. femtovg's `filter_image` allocated and
freed a texture and a framebuffer per call, 1.25 of its 1.27 ms; its draws cost almost nothing.

1. **Two passes of the shader stage's quad** (ADR-0184): across into a pooled scratch, then down
   into the pooled result, through one framebuffer the stage keeps. The walk flushes femtovg once
   per blur, and the stage restores the framebuffer and viewport with the rest of its state.
2. **From sigma 8, at a power-of-two fraction of the size.** The factor keeps the kernel within 4
   to 8 texels: 2 from sigma 8, 4 from 16, 8 from 32. Each halving is one bilinear read of a whole
   2x2 block, the last past an odd edge, so a low texel spans exactly `f` pixels at any size; the
   result is stretched back by one more read. The blur there is `sqrt(sigma^2 - (3f^2 - 1) / 12) /
   f`, removing the box's and the stretch's variance. On a 250x250 target, against femtovg's
   reference Gaussian at sigma 2, 6 and 8 and its own full-size pass at 16 and 32, it is within 3
   of 255, PSNR 53 dB or more. A grid stretched to the size instead misses by 7 at sigma 16.
3. **The reach is 3 sigma at any sigma.** The layer's offscreen, a glass's read area and so its
   repaint growth (ADR-0256, ADR-0258) widen with it, cut to the parent's clip as before.
4. **The pool keeps every size the current paint asked for**, past ADR-0217's cap of 16, since a
   blur at factor `f` holds `log2(f) + 1` of them: five glasses at sigma 32 hold 20. Evicting
   one would allocate it again next frame.

CPU ms per frame, headless RTX 3080 (proprietary driver), best of 7 x 200 frames with `glFinish`,
runs interleaved: a 240x110 glass pane, a 200x56 glass pill and a 200x56 `content_blur` pill,
recoloured each frame.

| Blur | sigma 0 | sigma 6 | Of it, the three blurs | sigma 16 | sigma 32 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| femtovg `filter_image` | 0.21 | 1.58 | 1.27 | as sigma 8 | as sigma 8 |
| This | 0.18 | 0.40 | 0.11 | 0.56 | 0.44 |

Rejected: femtovg's own draws for the passes, which cannot weigh taps; Kawase's dual filter, which
only approximates a Gaussian's sigma; one full-size pass at any sigma, whose taps grow with it.

ponytail: the pool's ceiling is the larger of 16 sizes and one paint's. Upgrade path: a byte
budget, once a surface's paint exceeds one.

**Amends ADR-0254** (decision 4: no sigma cap, no per-call allocation; and its rejected downsampling)
**and ADR-0256** (decision 7's cost, and its read area past 24 pixels) **and ADR-0217** (the pool
never evicts the current paint's sizes).

**and ADR-0256** (decision 7's cost, and its read area past 24 pixels).

## 0263. `capture.live` takes a frame rate, and `capture.region` crops at the source where it can

A live preview of the output it sits on loops at the refresh rate: its repaint damages the output,
which lands the next frame, which repaints. Uncapped at 165 Hz it cost 18-23% of a Mantle core plus
the compositor's copy.

1. **`live` is a boolean or a cap of at most N frames per second, N in (0, 1000].** `true` stays
   uncapped and `false` one-shot; anything else is a config error.
2. **Requests sit on a fixed `1 / fps` grid, not `1 / fps` after the last arrival.** The
   compositor's latency then overlaps the wait instead of adding to it, and a late wake or the
   poll's whole-millisecond rounding does not stretch the period. Over a period late, the grid
   restarts at the wake instead of bursting. Still one frame in flight. A frame landing early
   defers the request to the loop's poll deadline, beside `delay` and the GIF clock; no thread, no
   busy loop. N is a ceiling, not a rate: a request is answered only at the output's next repaint
   with damage, so `live = 60` on 165 Hz delivered 46-48 fps here, set by the rest of the screen's
   damage.
3. **`true` gets no implicit cap.** The captured output's refresh already bounds it, since a
   compositor answers once per repaint. A preview that should cost less says so with a number.
4. **`region = { x, y, width, height }`, in the output's logical pixels.** Every key required, `x`
   and `y` at least 0, the size positive, each at most 8192; past the output's edge it is clipped.
   `fit` places the region as if it were the whole frame.
5. **A region prefers wlr-screencopy; ext-image-copy-capture stays first otherwise.**

   | Protocol | Region | Scaled-down buffer |
   | :--- | :--- | :--- |
   | ext-image-copy-capture-v1 | None: `buffer_size` is the whole source, and `damage_buffer` is a client damage hint, not a crop | None |
   | wlr-screencopy-unstable-v1 | `capture_output_region`, logical pixels; the compositor scales to buffer pixels and clips | None: the `buffer` event names the size |

   Hyprland 0.56 offers both, so both bind and each source picks. Toggling `region` switches a
   source's protocol and recreates it, as an `output` change does.
6. **On ext, the crop happens at draw time.** The region becomes fractions of the output's logical
   size, so the buffer's scale, integer or fractional, cancels out. The draw fills the fitted crop
   and patterns the whole texture around it. The compositor still copies the whole output.
7. **A rotated or flipped output gets no ext crop.** Its buffer is untransformed, and the frame's
   `transform` event is applied nowhere yet, so the region's logical coordinates do not map onto
   it. The whole frame draws and a warning logs once per source. Amended by #64: an ext capture of
   a rotated or flipped output draws upright. The frame's `transform` event is kept per node
   (`Normal` when absent; a failed frame drops it), and the draw applies its inverse, as
   `wl_surface.set_buffer_transform` defines it, through a canvas matrix. The region stays in
   upright fractions and maps through the same matrix, so the ext crop works on any transform.
   wlr-screencopy carries no transform and compositors disagree: Hyprland 0.57 sends upright
   buffers, niri and Pinnacle native ones. The 90 and 270 directions are unverified on hardware,
   since Hyprland reports `Normal` for ext frames too. Amended by #64 (wlr): a wlr frame takes the
   output's `wl_output` transform only when it is a quarter turn and the buffer's shape crosses the
   upright extent's (landscape against portrait, at least 1 px off square). The extent is the
   region as the compositor clips it to the output, else the output's logical size. niri and
   Pinnacle's native buffers turn upright; Hyprland's upright ones match the extent and stay
   `Normal`. Rejected: applying the output transform always, which turns Hyprland's buffer twice.
   ponytail: 180, plain flips and extents under 1 px off square look the same either way and stay
   `Normal`, so they draw as sent on niri and Pinnacle; upgrade path: ext, or per-compositor
   detection.

Measured on Hyprland 0.56.2, release build, dma-buf path: a 480x200 overlay previewing the
3440x1440@165 output under it, 10 s windows, Hyprland's CPU above an interleaved baseline (7-10%).

| Case | fps | Renderer | Hyprland |
| :--- | :--- | :--- | :--- |
| `live = true` | 140 | 3.8% | +10.0% |
| `live = 60` | 46-48 | 1.7% | +5.3% |
| `live = 60`, 560x280 region (wlr) | 50 | 1.5% | +3.6% |
| `live = true`, 560x280 region (wlr) | 140 | 3.9% | +9.7% |

On dma-buf the copy is a GPU blit, so the frame rate, not the region, drives Hyprland's cost.

Rejected: an automatic cap at the drawing surface's refresh; downscaling on our side, which saves
the compositor nothing.

**Amends ADR-0248** (decision 1: both protocols bind, and a region picks wlr; decision 3: `live`
paces; and its frame-callback pacing ponytail).

## 0264. Each capability action is a method, and `:invoke` is gone

`mantle.lua` declared one `---@field invoke fun(self, command: "<name>", ...)` per action. LuaLS
3.18.1 merges those fields instead of picking the overload by the literal, so
`mantle.audio:invoke("set_muted", 0.5)` type-checked; only the Supervisor's `parse_action` refused
it, as a log line after the click.

1. **`mantle.audio:set_volume(0.5)`.** The capability userdata's `__index` answers each name in
   `shared::Capability::actions` with a function; the stub generator writes one
   `---@field <action> fun(self: XCapability, ...)` per serde variant. Both lists stay pinned to
   the enums by `the_renderer_action_names_are_the_serde_variants`. Amended by #88: the
   Renderer's list is generated by `renderer/build.rs` from the action schemas through
   `shared::schema::action_variants`, the reader the stubs use, so that test is gone. Order follows
   schemars: a doc comment added to a fieldless action moves it in the hints and stubs.
2. **No `invoke`.** Nothing needs dynamic dispatch: Renderer callers (`session_process`,
   `persistent_table`) name the action in Rust, and `call_method` resolves through the same
   `__index`. Keeping it would be a second spelling the stubs cannot type.
3. **A `.` call raises.** Each method checks its receiver is its own capability, so
   `mantle.audio.set_volume(0.5)` names the `:` form instead of sending `0.5` as the receiver.
   This retires the ponytail that kept `invoke` because an `__index` could not tell the two apart.
4. **An unknown key raises**, listing the actions, rather than reading `nil`: `mantle.audio.volume`
   (a missing `:get()`) fails on its line.
5. **Built-ins win.** mlua resolves `get`, `map` and `on_change` before `__index`, so an action by
   one of those names would never run; `every_roster_action_is_a_method_no_builtin_shadows` calls
   every roster action through its method. No current action collides. `brightness:set` and
   `storage:set` stay: the capability userdata has no `set`, and `Signal<T>` declares none.

Rejected: keeping `invoke` beside the methods (decision 2); named-argument tables, which ADR-0215
already rejected.

**Amends ADR-0052** (decision 1: actions are methods, not a generic `invoke`) **and ADR-0215**
(decision 3: one typed method per variant).

## 0265. A failed dirty re-resolve waits for the next change, and logs once per run

A pass that failed to apply re-marked the whole scene, so every later poll turn retried it: a
pointer motion, a frame callback or an unrelated push each ran a full-scene pass that failed the same
way and logged it again. One user saw one error 335 times in 6 s. The poll timeout never reads the
flag, so it was a retry per wake, not a spin.

1. **No re-mark.** A pass reads signals, sizes and time through marks, so only a mark can change its
   outcome. The failure resets the read tracker as before, and while it stands any mark takes the
   whole-scene scope, the lock branch's rule, so a push to a cell the tracker forgot still retries.
2. **One line per run.** A failure logs when its text differs from the last one; the run's repeat
   count logs when the text changes or a pass applies.

Trade-off: a computed that fails on impure input (`os.time`, a file) with no signal behind it now
stays failed until the next change instead of the next wake. The rescue banner still shows it.

## 0266. A failed pass collects every broken node before it rolls back

A pass stopped at its first error, so six broken widgets took six restarts. It now keeps walking
and reports them all; the outcome is unchanged: any error rejects the whole apply and restores the
prior scene.

1. **Siblings, list items and instances continue.** `prepare`'s child loop, `children` and
   `list` deserialization, and `Scene::apply_visiting`'s instance loop record an error and move
   on. Each record is one node's error, flattened into `LayoutError::Several`.
2. **A failed node's own remaining work is skipped.** Once any child fails, its parent returns
   before leavers and taffy wiring, and a failed instance is not solved or published. That work
   is built around a hole and could only fail again for a node already reported. A node whose own
   properties fail is not descended into: its children are unknown or would be walked under a
   parent the report already names.
3. **Two stops stay immediate.** `TreeTooDeep` returns at once: a node holding itself twice would
   walk 2^64 paths to the cap. An exceeded pass budget returns `PassBudgetExceeded` after the
   instance it hit.
4. **Once each, 20 shown.** Identical messages collapse (every item of one `itemfn`), and so does
   one declaration's error on several outputs, kept under its first instance id. The report lists
   20 and counts the rest.

Cost: a failing pass now runs the getters and item functions of every node after the first
failure, and later instances publish `geometry` before the rollback, as earlier instances already
did. Both are what a passing pass runs anyway.

## 0267. `mantle check` lays out again on generated sample pushes

Every capability reads `nil` during check (ADR-0044), and configs guard with `s and s.outputs or {}`,
so no `list` had a row and no `itemfn` ran: `text { contnet = o.name }` passed check and failed on
the first push. An empty payload does not help, since `{}.outputs` is `nil` too.

1. **Two passes, one evaluation.** Layout runs with every capability `nil`, then again after one
   push per capability through the same `hydrate` and `on_change` path a `StateSnapshot` takes,
   without re-evaluating `shell.lua` (ADR-0044 decision 2). Both passes stay: a config must survive
   the pre-push state too. Each error is labelled `before capability data` or `with sample
   capability data`; one both passes raise alike prints once.
2. **Samples come from the `*State` schemas.** `stubs::samples` walks the same schemars output as
   the stubs: every array one element, every `Option` `Some`, every map one `"sample"` key, every
   enum or tagged union its first variant, strings `"sample"`, integers `1`, numbers `0.5`,
   booleans `true`. A recursive `$ref` (a tray menu's `children`) ends in `[]`.
3. **A checked-in file, not a runtime hand-off.** `the_generated_stub_matches_what_is_checked_in`
   writes `renderer/src/check_samples.json` through `shared::check_generated`, and the Renderer
   `include_str!`s it. A new field or capability restales it and fails the golden test until
   `just stubs`, as for `mantle.lua`. Renderer tests read the same file, which a Supervisor-to-
   Renderer hand-off over `CHECK_ENV` would not give them, and the Renderer takes no dependency on
   the Supervisor.

Rejected: hand-written JSON per capability, which drifts from the types; a
`#[derive(Sample)]` on every `*State`, which adds a derive to every payload type to restate what the
schemas already describe; a sample pass per enum variant, which multiplies layout by the variant
count for errors a config author finds on the first live push.

Ceiling: one value per field. A branch taken only on `false`, a second enum variant or an empty
list is still reached only by the `nil` pass or not at all.

Amended: the samples are no longer checked in. The `*State` types moved to `shared::state`, and
`renderer/build.rs` writes the samples to `OUT_DIR` through `shared::schema::check_samples`, so no
golden test or `just stubs` run is needed and the Renderer still takes no Supervisor dependency.

Amended: the walker builds three sample sets, each its own pass after `nil`. `first` is the set
above. `alternate` takes every boolean `false` and every enum or tagged union its last variant, so
a branch taken only on `false` (a launcher dropping `no_display` entries, an unmuted icon) or on a
later variant runs. `empty` leaves every array and map empty, so an empty-state branch runs. These
replace per-field `examples` overrides: 65 payload booleans gate content both ways, so no single
default fits them. An error an earlier pass raised prints once. Ceiling: combinations of booleans
and enum variants between the first and last still never run.

Amended: a fourth set, `sparse`, is `first` with every `Option` field absent, since the others always fill
them and so hid a missing `nil` check.

## 0268. Nodes and derived signals record the line that built them

A layout error named its node by tree path alone (`row[0] > row[0] > text ...`), and a failing
`:map` by the line inside its function; neither said which line of which file to open. Lua's
60-byte `LUA_IDSIZE` also cut every absolute chunk name to `...2b41-2949-.../shell.lua:1`.

1. **Chunks are named relative to the config directory**: `@shell.lua`, and `@widgets/bar.lua`
   through a replacement for `package.searchers[2]` that runs the same `package.searchpath` and
   returns the same two values. `package.loaded` keys and ADR-0047's forgetting are unchanged.
2. **Each node constructor stores its caller's `file:line` under `__site`** in the props table,
   beside `kind`, and each derived signal (`:map`, `computed`, `delay`, `pulse`) in a user value.
   The site is one integer: an index into a thread-local, append-only table of chunk names, above
   the line. In a release build it adds 210 ns to a 250 ns constructor; a formatted Lua string
   added 285 ns. A 200-node `itemfn` rebuild pays about 42 µs.
3. **Thread-local, not per VM**: a refused child is formatted in `layout::node::spec`, where no
   `Lua` is at hand. The VM runs on one thread (ADR-0039), so the thread that records a site
   displays it.

A config iterating a node table with `pairs` sees `__site`. Rejected: a Rust map keyed by table
pointer, which a collected table's reused address would mislabel; recording sites only under
`mantle check`, which would leave the live error log and `mantle.rescue` without them.

## 0269. A `list` keeps its items while nothing its last build read has changed

Before, every pass that re-resolved a surface called `itemfn` for every item of every visible
`list` on it: a clock tick rebuilt a 30-item tray. Measured by `layout::scene::tests::list_pass_cost`
(release, six nodes a row, one text, a `clock` text beside the list), p50 per pass:

| rows | before, any write | after, `clock` written | after, `source` written |
|---|---|---|---|
| 12 | 0.30 ms | 0.17 ms | 0.29 ms |
| 50 | 1.09 ms | 0.53 ms | 1.06 ms |
| 125 | 2.66 ms | 1.25 ms | 2.57 ms |
| 500 | 10.8 ms | 4.9 ms | 10.7 ms |
| 125, no text | 2.14 ms | 0.97 ms | 2.11 ms |

1. **The unit is the whole list.** A build opens a read frame (the one a `computed` uses) around
   `source`, `itemfn`, `key` and the resolution of every item down its subtree, and keeps the
   cells it read with the write clock it started at and its `source`, `itemfn` and `key` by
   address and `limit` by value (`ListMemo`, on the retained node). A pass that finds all of
   them unchanged lays the retained items out again through the tick's Lua-free walk
   (`prepare_retained_children`) and notes the kept cells as the instance's reads, so the next
   write to one still dirties it. Per item would also skip the items a push left alone, but needs
   a read frame per item and a way to rebuild some items and keep others through
   `pair_children_by_id_then_position`; not built until a measurement asks for it.
2. **Skipping only `itemfn` was the smaller half.** Keeping the `VirtualNode`s and resolving,
   retargeting and parsing each item as before saves the `list` span, about 20% of the pass
   (ADR-0132's 19%). Keeping the resolved items saves about 53%; what is left is parse, solver
   nodes and the solve.
3. **Writes are stamped per cell, on one per-thread counter.** Every dirtying write goes through
   `DirtyFlag::mark_cell`; the quiet ones, the scroll clamp and the `geometry` publish, stamp too,
   so a layout write a build read is seen on the next pass whether or not it scheduled one. Per
   thread because a capability push writes through a `LiveSignalHandle`, which holds no `Lua`.
   `begin_evaluation` stamps every cell, so a reload rebuilds even a list whose functions survived it.
4. **`source` is read by the list, not by `resolve_properties`**, so a kept list does not run a
   filter bound to it. The field is raw like `hover` and `scroll`; the stub still says `Bound`.
5. **A clock is a write nobody makes.** A `delay` holding a pending value or a `pulse` with its
   window open marks the frame unsettled, and an unsettled list builds on every pass until both
   settle.

The cost is a contract. The engine sees signal reads only, so `itemfn`, `key` and every `map` bound
inside an item that reads `os.time()`, a mutable upvalue or a `source` table changed in place shows
what it read at the last build, until something it read through a signal changes. Before, those
refreshed on any write to the surface. ADR-0044's amendment named this hole for per-surface
invalidation; it is the same hole one level down, and `docs/nodes/list.md` states the contract.

Rejected: comparing each item's output after building it (the build is the cost); comparing
`source` by value (a capability push is a fresh table every time, and a table `:set` after an
in-place edit is the same one); a cache keyed by `NodeId` beside the scene (rollback recycles ids);
comparing `itemfn` by prototype and upvalues, so an `itemfn` written inside a function `child`,
a new closure each pass, could keep its items. That list builds every pass, as before; the docs say
to define it outside the builder.

**Amends ADR-0044** (decision 3: a list's build is cached across passes, invalidated per written
cell) **and ADR-0132** (item 3: the list half of delegate memoization is built, at the size above).

## 0270. A node resolves again only when a signal its last resolve read has been written

A write to any cell a surface instance read re-resolved every node on it: a 1 Hz clock `text` ran
the getters of all 377 nodes of a bar. Live profile of that bar: resolve 2.71 ms a pass, of which
running property getters is 1.85 ms, about 4.9 µs a node and linear in node count.
`layout::scene::tests::bar_pass_cost` (release, 203 nodes, 50 hover chips, one map each, a clock
written each pass): 0.33 ms to 0.24 ms of resolve a pass. The saving scales with what the getters
cost, which that fixture keeps trivial.

**The rule.** A node's resolved properties are recomputed only when a signal its last resolve read
(a `state`, `computed`, `:map`, capability, `hover`, `scroll` or `geometry` cell) has been written
since, or its declaration changed. Otherwise the pass keeps the properties it resolved last time and
runs no Lua for that node. The node's children are still walked; each decides for itself.

1. **The unit is one node's own resolve**: `resolve_properties`, a surface root's function `child`,
   and `retarget`. A read frame (ADR-0269's) around it keeps the cells read, with the write clock
   taken before it. A later pass whose raw property values are the same Lua values and whose cells
   are unwritten since advances the kept tweens (`node::advance`, as a tick does) and reuses the
   kept properties; it notes the kept cells as the instance's reads, so the next write to one still
   dirties the surface (ADR-0044's amendment, constraint 1).
2. **A declaration change is a miss.** Raw values compare by identity for tables, functions and
   userdata and by value for scalars and strings, so a node an `itemfn` or a function `child` built
   afresh resolves again when its declaration holds a table, function or signal.
3. **What freezes.** A getter reading anything but a signal: `os.date()` or `os.time()` with no
   signal behind them, `os.clock()`, `math.random`, an upvalue or global changed without `:set`, a
   file. It shows what it read at its last resolve until a signal it read changes. Before, it
   refreshed on any write to its surface. A surface root's function `child` runs again only when the
   root resolves again: a signal it or the root's own properties read changes, or a reload. A pending `delay` or open `pulse` reads the clock and keeps
   its node resolving every pass (ADR-0269 decision 5).
4. **The fix for authors** is to derive time from a signal: `mantle.system:map(function(s) return
   os.date(fmt, s.time) end)`, or a `state` a `timer` writes.
5. **Errors are unchanged.** A failed pass rolls back to the last good tree and its memos, whose
   stamps predate the write that broke the node, so the next pass resolves it again (ADR-0265,
   ADR-0266). A node with no retained partner, or whose partner changed kind, always resolves.

This is ADR-0044's amendment carried one level down: it said per-node invalidation needs "a stated
reactivity contract -- a getter reads only signals and pure data" first. This entry states it. It is
ADR-0269's contract for `list` items, now for every node; `ListMemo` stays, since it skips `itemfn`
and pairing, which a per-node memo cannot.

Rejected: comparing each resolved value after running its getter (the getter is the cost); a memo
keyed by `NodeId` beside the scene (rollback recycles ids, as for ADR-0269).

**Amends ADR-0044** (decision 3: every node's resolve is cached across passes, invalidated per
written cell) **and ADR-0121** (a function `child` is no longer called on every pass).

## 0271. The idle trim runs after a bulk release, not on every settle into sleep

ADR-0124's trim (full Lua GC plus `malloc_trim(0)`) ran when an active turn settled into a sleep
with no deadline. Both ways wrong: a config with a re-arming `timer` never reaches an unbounded
sleep, so it never trimmed (10.1 MiB of free glibc heap held on a live session); a config without
one trimmed after every 1 Hz clock push.

1. `App.pending_trim` is set by the events that free memory in bulk: startup, `release_bound`
   (every hide, destroy, unplug, popup close, lock teardown), an applied reload, and a pass that
   leaves the scene a quarter below its node high-water mark.
2. The loop trims once before its next `poll` when set, whatever deadline is pending.
3. Not triggers: image eviction (GPU memory; decodes over 1 MB are already mmap'd) and an animation
   settling (frees nothing large).

Trade-off: a trim can land between two animation frames, one frame's hitch per release event.

**Amends ADR-0124.**

## 0272. A derived signal's plain-data table result compares by value

A `:map` returning `{ { text = hour, bold = true } }` or `{ key = "", elapsed = 0 }` from a 1 Hz
snapshot re-resolved its readers every second, because a fresh table never equals the last one.

1. A computed keeps an owned snapshot (`tracking::Plain`) of its last output when it is plain data:
   scalars, and tables with no metatable, scalar keys and plain values, 256 entries in all. Equal
   snapshot, no change. Owned rather than the table itself, which rooted `M.x = computed(...)`'s
   module across reloads; taken at settle, so an in-place mutation still reads as a change.
2. `state:set` compares the held value live (`same_value`): a different plain table equal entry for
   entry is skipped, but the same table anywhere in either is a write, since mutating in place and
   setting it again is how a writer signals a change.
3. Anything holding a function, signal, userdata or metatable, or past the budget, keeps the old
   rule: a change whenever an input was written.

Trade-off: a table result costs one walk and copy per re-run; the budget caps it.

## 0273. A `list` item builds again alone when only its own reads were written

ADR-0269 kept a list's items while nothing its whole build read had changed, and built every item
when anything had. A hover crossing writes the `hover` cell of the item under the pointer, which
the whole build read, so crossing one row of a 500-row list called `itemfn` 500 times.
`layout::scene::tests::list_pass_cost`, release, one item's `hover` written each pass, p50:

| rows | before | after | `clock` written, for scale |
|---|---|---|---|
| 12 | 0.32 ms | 0.10 ms | 0.10 ms |
| 125 | 4.0 ms | 1.15 ms | 1.0 ms |
| 500 | 16 ms | 4.5 ms | 4.4 ms |

1. **Two read sets.** The list's own: reading `source` and each `key` call, since a key is an
   item's identity. Each item's own: its `itemfn(element)` call and its subtree's resolution, one
   frame each, merged. A write to the list's set builds every item, as before; a write to one
   item's set calls `itemfn` for that item alone, with the element and key it was built from, and
   resolves it against its retained node. The other items are laid out again as they are.
2. **Only pairing places a new identity.** An item built again as another kind or under another
   `id` (a key-less `itemfn` choosing its `id` from a signal) sends the whole list through a build.
   Its `itemfn` runs twice that pass; the nodes built first are not handed over.
3. **The kept items stay in order.** A kept list holds as many items as its memo, in build order,
   so item `i` is retained child `i`; any other count builds the whole list.

Rejected: comparing the rebuilt item's output to the kept one (the build is the cost); a memo per
item keyed by element identity, which would also keep the items a push left alone but needs the
source compared element by element, and a capability push is a fresh table every time.

**Supersedes ADR-0269 decision 1** (the unit is the whole list).

## 0274. A wheel scrolls the retained tree in place when no getter reads the offset

A wheel or touchpad frame wrote the `scroll` signal and scheduled a full pass: resolve walk, parse,
a new solver tree, the solve. The offset is a shift `finish` applies after the solve, so the pass
recomputed a layout that had not changed. `layout::scene::tests::scroll_cost`, 500 rows, release,
p50: 2.4 ms a pass, at 60 to 120 frames a second; 0.06 ms in place.

1. **In place when only `scroll` slots read the offset.** `Scene::scroll_in_place` walks every
   retained tree. When no node a pass would resolve read the cell through Lua (a getter, `:map`,
   function `child` or `list` build), it moves each visible container's children from the offset
   they carry (`ResolvedNode::scrolled`) to the new one, clamped against the extent they already
   take, writes the clamp back quietly, and publishes `geometry`. Otherwise the wheel writes the
   signal as before and a pass runs.
2. **A slot is the surface's read, not the node's.** `resolve_properties` no longer notes a node's
   own `scroll` slot in its read frame; `scene::resolve` notes it to the instance outside it. So a
   node's memo holds the cell only when Lua read it, which is the test in 1, and a scroll write no
   longer resolves its container again.
3. **What follows a pass follows this too.** The wheel handler marks the moved surfaces stale for a
   repaint, pushes their input and blur regions, and re-runs hover under the resting pointer; a
   `geometry` rect the move changed marks its readers dirty, as `settle_geometry` does.

The ceiling: a `scroll` slot inside a `list` item is that item's read (ADR-0273), so that list
still falls back to a pass. Noting a slot to the instance alone, outside every frame, needs a
tracking call `lua::signal` does not have.

**Amends ADR-0069** (decision 4: the pass is no longer the only place the offset is applied).

## 0275. A clock-driven signal lands as a write to its own cell

A `delay` coming due or a `pulse` window closing changed its answer with no cell written. A read
of one pending put a sentinel in the read set that counted as always written, and the due wake
dirtied the whole scene. Two passes could then open on one clock: a pill whose `delay` landed
stamped its collapsed width no newer than the memos of the pass before, and stayed open.

1. **Each `delay` and `pulse` owns a cell.** A read notes it; the wake list holds one
   `(due, cell)` per signal, and a due wake writes that cell. Only its readers resolve again, and
   a pending signal no longer rebuilds its readers on every pass until it lands.
2. **A computed changed in a pass is stamped at its newest input.** The pass-open clock stood for
   every change a pass makes. A computed first run after a write the pass itself made, a published
   `geometry` or a getter's `set`, changed after the surfaces resolved earlier in the pass read
   it; stamped at the pass open, the next scope took it as already seen and those surfaces kept
   the old value. `Output::settle` stamps `max(pass open, newest input stamp)`.

The ceiling: a read after the due time but before the wake adopts the new value with no write,
so readers that kept their memo lag until the wake writes the cell, within the same loop turn.
A computed reading `os.time` or an upvalue still changes with no cause.

**Amends ADR-0153 and ADR-0270** (the pull-based wake and its scene-wide dirty).

## 0276. The pacman check runs pacman's own tools, not libalpm

Linking libalpm tied the binary to `libalpm.so.16`: it could not start on Fedora or Debian, and a
pacman soname bump would break it on Arch. The check now spawns tools pacman ships or depends on.

| Step | Command |
| :--- | :--- |
| Repos and mirrors | `pacman-conf --repo-list`, `pacman-conf --repo <r> Server` |
| Sync | `curl --time-cond <db> --remote-time` per repo, mirrors in order, into `$XDG_RUNTIME_DIR/mantle/pacman/sync` |
| Outdated | `pacman --dbpath <that root> -Qu` |
| Sizes, repository | `-Sddp --print-format '%n %s'` (download, `0` once cached), `-Si` (repository, installed size) |
| AUR | `-Qm` for the foreign packages, `vercmp` per changed version |

1. **`curl` syncs, not `pacman -Sy`.** `-Sy` refuses a non-root user even with `--dbpath`;
   `checkupdates` gets past that with `fakeroot`, a dependency outside `base`. `curl` is one pacman
   already requires. Reads (`-Q`, `-Sp`, `-Si`) run as the user.
2. **The re-exec check worker and its `malloc_trim` rationale (ADR-0127) go.** libalpm's ~55 MiB
   parse heap now lives in the `pacman` children and leaves with them; the Supervisor holds
   strings. No libalpm lock is taken, so the killed-sync lock cleanup goes too.
3. **Every call runs under `LC_ALL=C` with `--color never`**; the parsers are pure.
4. **`IgnorePkg` entries drop out**, since `-Syu` will not take them; libalpm's diff listed them.

Costs: text parsing of pacman's output; `installed_size` comes from `-Si`'s two-decimal KiB or MiB,
up to ~5 KiB off; no `.db.sig` is fetched, so a `DatabaseRequired` repo fails the check.

The `Backend` trait is unchanged, so a dnf or apt backend is a sibling module.

**Supersedes ADR-0034.4** (the `alpm` crate) **and ADR-0127's trim** (libalpm's parse heap).

## 0277. apt checks in a private list directory and upgrades without removing

Debian and Ubuntu get an `apt` backend behind the ADR-0134 trait, found by `apt-get` on `PATH`
and a non-empty `/var/lib/dpkg/status`, after `pacman` and before `dnf`, which Debian packages.

1. **The check is `checkupdates` for apt.** As the user, `apt-get update` refreshes lists into
   `$XDG_RUNTIME_DIR/mantle/apt` (`Dir::State::Lists`, `Dir::Cache`), and `apt-get -s` simulates
   the upgrade against them and the real dpkg status. A repo that fails to refresh fails the
   check (`--error-on=any`, apt 2.1.16+) rather than leaving its old lists read as current. A
   non-root run takes only its own directory's lock and skips the `_apt` sandbox. A `-c` file
   `#clear`s the `APT::Update` hooks, which would otherwise run as the user on every check and
   poke PackageKit, command-not-found and the motd.
2. **The upgrade is `upgrade --with-new-pkgs`, not `dist-upgrade`.** It installs new
   dependencies (a kernel ABI package) and never removes one; unattended with `-y`, a removal is
   the step a user should see first. A package that needs one is held back, listed by neither the
   check nor the install, until the user runs `apt full-upgrade`. Ubuntu's phased updates are held
   back by apt itself, the same way in the simulation and the install.
3. **The install runs `apt-get update` as root first**, through `pkexec env ... sh -c`, rather than
   reusing the check's lists: those are user-writable, and root would install from them.

The ceiling: progress counts `Setting up` lines against the summary line, so the download shows as
step `0`. `APT::Status-Fd` would report it, as a percentage the step fields do not hold.

## 0278. The tray exposes `ContextMenu`, spools menu icons, and filters invisible items

Amends ADR-0031 §4, §5, §7 and ADR-0074.

1. **`ContextMenu` fallback.** Applications without a DBusMenu rely on `org.kde.StatusNotifierItem.ContextMenu(x, y)`
   to display their native popup menu on right-click. `mantle.tray:context_menu(id, x, y)` calls this method
   verbatim, giving Lua shells a right-click fallback when `item.menu` is nil.
2. **Filter invisible menu items.** DBusMenu defines `visible: bool`, defaulting to true. `parse_menu_node` drops
   items where `visible == false` rather than passing them to Lua, matching Qt/GTK behaviour and preventing
   hidden contextual items from cluttering menus.
3. **Signal tracking.** Menus update on both `LayoutUpdated` and `ItemsPropertiesUpdated`, refreshing toggle states
   and dynamic labels that change without bumping menu layout revision. `NewMenu` re-fetches the menu when Qt/KDE
   applications replace the menu instance.
4. **Spool DBusMenu `icon-data`.** Applications send raw PNG bytes under `icon-data` instead of theme names in
   `icon-name`. When `icon-name` is absent or empty, Mantle validates the 8-byte PNG header and a 512 KB cap
   (`MAX_MENU_ICON_BYTES`), writes the image to `/dev/shm` as `{stem}_menu_{id}.png`, and populates `MenuItem.icon_name`
   with the path. The renderer's `icon` element accepts absolute file paths directly, so Lua shells require no second
   node kind.

## 0279. Named secure submissions use the session Secret Service

`secure_submit = { capability = "secrets", action = "store", name = … }` sends UTF-8 bytes
through the existing native secure frame. The Supervisor stores them with the session Secret
Service under schema `io.github.anasgets111.mantle.Secret` and public attribute `name`. This
schema is the lookup contract for other applications, so changing it would strand stored entries.
A duplicate name replaces its earlier item (`CreateItem` with `replace` true).

The session algorithm is `plain`: the bytes cross the session bus unencrypted. Any process
running as the user can already read an unlocked collection's secrets over the same bus, so session
encryption adds no boundary and a DH session would pull a crypto stack for nothing. zbus's own
message buffer holds the bytes unzeroized and is out of reach.

No fallback file is written. An encrypted file would need a separate key source, and a plaintext
file would break the secure submission contract. A missing or failing service publishes
`unavailable` in `mantle.secrets.entries[name]`; the status contains no value bytes. The store
works like libsecret: it creates a missing default collection and unlocks a locked one, each time
through the service's own `org.freedesktop.Secret.Prompt` (empty window id, first `Completed`
signal; a dismissed prompt fails the store). A prompt waits for the user's answer: gnome-keyring
keeps its dialog open on `Dismiss` and still unlocks from it, so a timeout would only lose the
secret. Each service call times out after 25 seconds, reports `timed_out` as the final state, and
the name is free again then. A service that vanishes mid-prompt fails the store.

## 0280. Parley shapes text while FemtoVG keeps painting it

Mantle uses Parley for shaping so Lua can gain line height, spacing and OpenType styling without
replacing the renderer's glyph painting path. Fontconfig still selects files, fontdb shares their
mapped bytes with Fontique and FemtoVG, and the worker keeps its shape cache (ADR-0043, ADR-0211).
The trade-off is a larger dependency tree and slightly different text metrics; live CPU and memory
tests showed no reliable performance gain, so styling is the reason to make this switch.

## 0281. Invalidation memo handover and 2.5ms evaluation budget

Tightens the per-evaluation Lua CPU cap from 5ms to 2.5ms and hands the evaluation memo over from invalidation scope calculation into the layout pass.

1. **Memo handover across re-resolution.** `re_resolve_if_dirty` enters `EvaluationMemo` before taking the dirty scope and retains it through `Scene::apply_locked`. Computeds rerun during `take_scope` populate the memo table and are served directly during the layout pass instead of computing twice. Clean invalidations, empty filtered instances, or failed layout passes drop the memo and clear the table.
2. **2.5ms CPU budget.** 5ms exceeds a 240Hz frame window (4.16ms) and consumes over 70% of a 144Hz window (6.94ms). Reducing `CPU_CAP` to 2500 µs bounds evaluation time to fit high-refresh display deadlines while preserving headroom for Lua signal chains.

Amendment (2026-10-07): a failed evaluation is memoized for the pass too. Under CPU contention a
computed overran its cap and every reader ran it again, 2.5ms each: resolve went from 135 to
740 ms/s, and the load fed itself. The failure is kept only while a pass is open and only when the
computed's own budget started fresh, so the frame's dry run cannot fail the pass and an overrun of
a reader's spent budget is not served to other readers. The next pass runs it again.

## 0282. Sysinfo capability: disk, GPU, and network throughput telemetry

Extends `mantle.sysinfo` with `disks`, `gpu`, and network throughput telemetry (`net_rx_bytes_sec`, `net_tx_bytes_sec`), configurable via `disk_interval`, `gpu_interval`, and `net_interval` (ADR-0035).

1. **Storage telemetry.** Queries `lsblk --json --bytes` to extract physical block devices and their mounted partitions, counting each filesystem once even when it has multiple mountpoints.
2. **GPU telemetry normalization.** Linux lacks a unified GPU kernel telemetry interface. The supervisor detects available backends (`nvtop -s`, `nvidia-smi`, or AMD DRM sysfs) and maps load, memory, and temperature into `GpuTelemetry`. When no tool or device is found, `gpu` remains `nil`.
3. **Intel Arc temperature.** Adds `"i915"` and `"xe"` to `GPU_TEMP_PREFERENCE` in `temp.rs` so discrete Intel cards report hwmon temperature alongside AMD and NVIDIA.
4. **Network throughput.** Samples `/proc/net/dev` across non-loopback interfaces. The first tick stores baseline counters; later ticks compute transfer rates over elapsed monotonic time.

## 0283. Shader nodes may supply a vertex stage

A `shader` may name a `.vert` file to calculate values once per quad vertex and pass them to its
fragment stage. The engine still supplies the quad position and UV, and binds `progress`, `size`
and `params` to both stages. The pair is cached by both file versions. This keeps particular SDF
shapes in config code while avoiding repeated shape placement for every fragment.

Compositor blur regions remain defined by boxes. A shader's painted alpha is only available on the
GPU; sampling it for a Wayland region would require a synchronous readback on animated frames.

Superseded by ADR-0287: the vertex stage is removed.

## 0284. Button clicks may request plain textfield focus

`focus(name)` returns a handle for a plain `textfield`; `:request()` is accepted during a button's
`on_click`. The renderer applies the request after that click's state has resolved and before
autofocus or repaint. It searches only the click's keyboard-focused surface and skips hidden,
leaving, masked, and inert fields. The first matching field in document order wins.

The request restores a retained draft and caret for the same field and calls no edit callback.
`autofocus` keeps its separate empty-draft behavior. Requests outside a click are ignored so an
unrelated later pointer serial cannot give a stale callback authority over keyboard focus.

Amended by ADR-0295: any node's `on_click` may request focus; `button` is removed.

## 0285. Named motion clocks share progress across property tweens

`motion(name, initial, duration, easing?)` owns a linear 0..1 phase. An `animate` entry may bind to
it with `clock` and a progress-0 `from`; the ordinary property value is the progress-1 endpoint.
Several nodes and shader progress read that same clock during compositor frame ticks, with no Lua
callback per frame. A retarget starts at the sampled position and travels at one full-range unit per
duration, so reversal keeps position and speed. The clock's named identity survives re-evaluation.

The clock applies easing when properties sample its phase. Reversal retraces the same curve with
no inverse easing or Lua callback per frame. The shared entry remains retained at rest so a later
target can wake it without recreating the node.

A clock-bound `animate` entry accepts either `from` and the property's target, or `keyframes`.
Keyframes walk once across the clock's progress; their segment durations are relative weights,
and absent durations have weight 1. Per-frame easing still applies inside each segment. `loops`
and entry-level timing remain invalid because the clock alone owns the run. Easing that overshoots
the clock's endpoints holds a keyframe sequence at its first or last value.

Superseded by ADR-0287: `motion()` is removed.

## 0286. Eased `animate` reversals shorten their run

An eased tween returning to its previous endpoint uses the CSS transition reversing-shortening
factor. It retains the logical start and factor across repeated reversals and unrelated layout
passes. The new tween still starts from the value on screen and applies its easing over the shorter
duration. A different target or changed timing starts a full run. Springs keep their velocity and
keyframe sequences keep their own run rules; shared `motion` clocks retain exact phase reversal.

Amendment: an entry's `reversal = "full"` opts out and turns back over the whole duration. It keeps the
logical start, so the blur cut (ADR-0195) does not move. Shortening stays the default.

## 0287. Remove `shader.vertex` and `motion()`

Both shipped without a need that the rest of the engine could not already meet.

| Feature | Covered by | Cost removed |
| --- | --- | --- |
| `shader.vertex` (ADR-0283) | The quad has four corners, so a vertex stage yields either a per-quad constant, which `params` passes, or a corner blend, which the fragment derives from `v_uv` | A second GLSL contract, a two-file cache key, `.vert` watching |
| `motion()` (ADR-0285) | ADR-0286: entries sharing a duration and easing start in one pass and reverse together | A second animation model, a global, `Motion::Shared` |

The one case `motion()` alone served is a staged keyframe run that unwinds mid-flight. Revisit with
a concrete config that needs it; the clock design in ADR-0285 still applies.

## 0288. Named state takes `on_change`, queued after the write

`mantle set`/`toggle` write named state from outside Lua (ADR-0112), so an effect that must follow
a state had no Lua on that path. Capabilities have `on_change` (ADR-0115); state was the one
writable kind without it.

1. `s:on_change(fn(current, previous))` on a `state` signal. Any other signal kind raises, so maps
   stay side-effect free.
2. Every write path queues it: `:set`, `mantle set`, `mantle toggle`. Declaration and a reload's
   re-seed do not.
3. The queue runs once per turn before the layout pass, not inside the writer: one drain covers
   clicks, timers, process output, capability handlers and socket frames. A written state fires
   once per round, compared against its value before its first write; a change undone before the
   drain fires nothing.
4. A handler's write queues the next round. After 8 rounds the rest are dropped with a logged
   error: deeper than a hand-written chain, and a loop costs at most 8 rounds of 2.5 ms budgets.
5. ADR-0115 decisions 3 and 4 hold: cleared with capability handlers before each evaluation and
   after a failed one, with the queue; each handler budgeted; a raise is logged, the value kept.

Rejected: an `action` routing open/close plus `mantle call` keybinds. It leaves `mantle set`/`toggle`
bypassing the effect and cannot cover a write it does not own. Resetting a surface's own state when
it closes is ADR-0289's `reset_on_close`, not this hook.

Consequences: a handler sees the value at drain time, not per write. A candidate evaluation that
applies no scene keeps its handlers, as its capability handlers and actions do.

Amendment, ADR-0441: a failed evaluation puts the handlers and queue decision 5 cleared back.

## 0289. A surface resets the state it lists when it closes: `reset_on_close`

Named state keeps its value while its surface is hidden, so a reopened menu showed its last query
or an armed confirmation. The surface owns the open/close lifecycle, so it declares what to reset.

1. `reset_on_close = { ... }` on `panel`, `window`, `popup`; not `lock`. Entries are `state` and
   `scroll` handles; anything else fails the evaluation naming the surface and entry.
2. A state returns to the `initial` the evaluation on screen declares (what `mantle toggle`
   restores); a scroll to offset 0. Each is an ordinary write: readers re-resolve and a changed
   state runs its `on_change` (ADR-0288).
3. Closing is a declared surface losing its last shown instance, checked once per turn after the
   turn's shows and hides: `visible` false, removed by a reload, last output gone, a popup's parent
   closed. A surface never shown, a failed reload, a same-id rebuild, occlusion and focus loss are
   not closes. The list comes from the evaluation that showed the surface, so a reload that drops
   it still resets.
4. The reset runs after the unmap, so the closed surface never paints it; a reset owes the loop one
   more pass before it sleeps.
5. Plain `state` keeps its value; listing it is the opt-in. `textfield` drafts are unchanged.

Rejected: a surface-owned state kind. State is declared at the config's top level before any
surface exists, and a named value stays reachable by `mantle set` and while debugging. `on_change`
alone cannot see a surface whose `visible` is derived or whose output disappears.

Consequences: the check is one pass over tracked surfaces per turn. A state listed by several
surfaces resets when any of them closes.

## 0290. A re-evaluation finishes the collector's cycle before its pass

Lua 5.4's incremental collector runs in whatever allocation crosses its debt, and a sweep step
counts one unit per object while freeing costs about 1 ms per MiB. After a reload, the pass's
getters paid for sweeping the old evaluation: across 100 reloads of a real config, a trivial
getter's charge reached 1.65-3.5 ms, over the 2.5 ms cap, in 1 of 5 quiet runs.

1. A successful re-evaluation runs a full collect before its apply. The pass starts with a heap's
   worth of credit: max charge fell to 47-178 µs; the collect costs 3.6-5 ms per reload and reload
   CPU rose 0-8%.
2. Rejected: `gc_stop` around each budget. `LUA_GCRESTART` zeroes the debt, so every restart begins
   a cycle: 2.5x reload CPU, 4-10x under steady churn. Also rejected: generational mode (7.6 ms
   charges at 8 MiB live), a smaller step size alone (not a bound: 4.7 ms at 8 MiB), and
   subtracting GC time from the charge (Lua exposes no GC hook or counter).

ponytail: steady-state churn still sweeps inside getters, 1.1 ms at 2 MiB live and up to 9 ms at
32 MiB. Upgrade: `step_size(10)` (2-4x lower max at equal CPU), or collect at other bulk-release
points.

Amends ADR-0271.

Amendment, ADR-0443: steady churn no longer sweeps inside getters; the main loop collects between frames.

Amendment, ADR-0443: a reload no longer collects before its apply. Both evaluations are live then, so the
collect freed little, raised the peak (41 to 32 MiB without it at 80k rows) and cost up to 14 ms. A heap past
ADR-0443's limit can still be collected during one.

## 0291. The Renderer decodes capability action arguments before sending them

A wrong argument (`mantle.lock:set_unlock_animation("fast")`, an empty `processes:start` name, a
relative `files:watch` path) reached only the Supervisor's `parse_action`, as a warning after the
click; the config line that sent it never learned. ADR-0264 named that gap.

1. One definition, two decodes. The `*Action` enums, their field types, the positional decoder and
   the `non_empty`/`lua_list`/`absolute` helpers live in `shared::action`. `Capability::send_action`
   runs `shared::action::check` on each call and raises `mantle.<cap>:<action>: <serde error>`,
   sending nothing.
2. The Supervisor still decodes. The Renderer is untrusted (ADR-0114): its check is for the author,
   the Supervisor's for safety.
3. Only shape errors raise. Checks that need live state (an unknown profile, MAC or ID) stay in the
   Supervisor log.
4. `SignalName`'s targeted move and `session_process`'s own `stop_signal` check fold into this.
5. `IdleAction` stays in the Supervisor: `mantle.idle` has no Lua actions, and the Renderer's idle
   registry builds those commands from typed Rust values.

Cost: ~500 lines moved to `shared` with no new dependency; an enum edit rebuilds both binaries.

Rejected: a generated per-action schema validated in the Renderer (a second source of truth and a
validator dependency); an asynchronous error frame (no Lua line to report against); the status quo
with LuaLS types (cannot see `non_empty`, `absolute` or out-of-range values).

Amends ADR-0215 decision 2 and ADR-0264.

## 0292. The bulk-release trim waits for quiet and keeps 5 s apart

ADR-0271's trim (full Lua GC plus `malloc_trim(0)`) ran before the next sleep after any request. A
list filter that narrows the scene a quarter per keystroke requested one per key: 2.4% of busy main
time on a 1000-row list, plus a stall per key.

1. `wayland::trim::Trim` holds one due time. Each request restarts a 1 s settle wait, never earlier
   than 5 s after the last trim; the loop's poll deadline wakes it.
2. A burst of N requests costs one trim after it ends.

ponytail: steady typing defers the trim until it stops. Upgrade: cap the deferral.

Amends ADR-0271.

Amendment, ADR-0443: a due trim asks for two sliced cycles instead of one full collect, since Lua may be
part way through one nobody started, then runs `malloc_trim` once no surface waits for a frame, or after 1 s.
Longest pause at 12 MiB: 5-8 to 3 ms.

## 0293. A `list` item's bound signals resolve it again; only its `itemfn` reads build it again

ADR-0273 merged an item's `itemfn` reads with its subtree's resolve reads, so a write to a signal
every row binds (`background = theme.bg`) called `itemfn` for every row: 25-30 ms on a 1000-row
list, the one pass that held a bar for two frames. `layout::scene::tests::list_pass_cost`, release,
a `theme` state bound as one rect's `background` in each row, p50:

| rows | before | after | `clock` written, for scale |
|---|---|---|---|
| 12 | 0.38 ms | 0.18 ms | 0.16 ms |
| 125 | 3.7 ms | 1.7 ms | 1.2 ms |
| 500 | 16.5 ms | 7.1 ms | 5.2 ms |

1. **Two read sets per item, one stamp.** `ItemMemo` keeps what the `itemfn` call read apart from
   what resolving its subtree read. A write to the first calls `itemfn` (ADR-0273). A write to the
   second alone hands the pass the item's kept declaration (its `ResolveMemo`'s raw map), so each
   node's own memo (ADR-0270) reruns only the getters that read the written cell. The stamp moves
   to the pass and the subtree set starts empty; the `itemfn` set held up to the old stamp, so it
   holds since the new one.
2. **Observable.** `itemfn` runs fewer times; one that reads `os.time()` or a mutable upvalue shows
   it longer, until a signal it read with `:get()` or the source changes. That is ADR-0269's
   contract, now without the refresh a bound write used to give it.

Rejected: comparing rebuilt items (the build is the cost, as in ADR-0273).

**Amends ADR-0273** decision 1.

## 0294. An instance's solver tree outlives the pass

Every pass built a new taffy tree and solved it, so a colour write paid for a full layout. On a
1000-row column whose rows all read one colour, the solve was 3.6 ms of a 9.3 ms pass.

1. `Scene::solver_trees` keeps one tree per instance across passes and ticks. `prepare` reuses a
   retained node's solver node and writes its style, measure or children only when they differ, so
   taffy's own dirty marks decide what lays out again. A pass that changed nothing the solver reads
   is a cache hit at the root: the 3.6 ms solve became 0.6 ms, all of it the read-back. A text
   change in one row fell from 3.6 to 1.0 ms.
2. The test is the solver's inputs, not `PAINT_ONLY`. A property outside that list that does not
   change the taffy style (`transform`, `cursor`) also lays nothing out, and the list stays the
   tick's answer to a question a pass never asks.
3. A `Some` solver id is always valid in the instance's cached tree. A pass or tick that finds no
   cached tree clears every id in the retained tree first, frozen subtrees included; a failed pass
   or tick drops the tree it wrote. A dropped or leaving node takes its subtree out of the tree.
4. A surface root keeps the size `solve_instance` patched in; comparing it would dirty every
   `window`, `lock` and `Fill` root on every pass.

Cost: about 1.1 KiB per laid-out node stays resident (taffy's 552 B style, two 76 B layouts, a
368 B cache), about 4.5 MiB for a 4000-node scene.

ponytail: an unchanged node still builds its taffy style and measure to compare, about 0.3 µs a
node. Upgrade: skip nodes the resolve kept whose parent kept its axis.

Rejected: a pass-level paint-only classification beside the tick's. It would need a diff of every
node's properties against a second list, and a layout write would still rebuild the whole tree.

Amends ADR-0077's fresh tree per apply.

## 0295. Pointer handlers are common properties, and `button` is removed

`on_click`, `on_drag`, `on_wheel` and `submit` were `button`'s own rows. They are now the
`pointer(ALL)` group in `properties.rs`, so every kind takes them, and `button` was left a `rect`
under another name.

1. **Handlers are common.** Hit dispatch, the input region and the default `"pointer"` cursor read
   the handler, not the kind: the innermost node with a handler for the event wins, as it did among
   buttons.
2. **`button` is removed, not aliased.** A clickable box is the `rect`, `row` or `column` it already
   wraps: one node fewer per control, one kind fewer to document. Its constructor stays only to raise
   `button was removed: put on_click on a rect, row or column`, so a stale config fails at the line
   that calls it instead of at "attempt to call a nil value"; it has no stub.

Consequences, each a case a `button` never reached:

- A surface root with a handler claims its whole box as input region; a painted root without one
  still claims only what it paints.
- A press on a `textfield` that takes the keyboard goes to the field, even with `on_click` on the
  field or around it.
- A node that is both a `scroll` container and `on_wheel` scrolls; the handler never fires.
- A `text` with `on_link` and `on_click`: a link run takes the click, the plain words fire `on_click`.

Rejected: keeping `button` as an alias of `rect`. It costs a kind row, a page and a stub to say
nothing a `rect` does not.

Amends ADR-0116, ADR-0204, ADR-0214 and ADR-0284.

## 0296. Read config tables through their stub declarations

A config table is read through its `lua_shape!` declaration and each field's `Input` type. The declaration supplies the parser, accepted keys and Lua stub. Range and cross-field checks stay in the shape's conversion function.

Trade-off: type errors use the stub spelling instead of tailored prose.

## 0297. A node mask owns a direct child subtree

`mask = { node = "id" }` names a direct child, keeping layout, reconciliation and resource
tracking in the existing child tree instead of adding cross-tree ownership and cycle detection.
The mask child contributes to flow sizing but is excluded from content paint, input, focus and
compositor regions; a stacking `rect` with explicit dimensions keeps it from sizing the content.
Its alpha and the content render through two pooled targets, and allocation failure draws
neither, so masked content cannot leak unmasked.

Amends ADR-0255's exclusion of node masks and decision 7 for node masks.

## 0298. Window capture joins exact Hyprland IDs in the renderer

`capture.window` accepts the existing window ID by joining Hyprland's address mapping to an ext
foreign-toplevel capture handle on the renderer's connection. This keeps buffers, pacing and
painting in output capture's pipeline; title or app-ID matching is ambiguous, and other
backends need an exact ID bridge and a window capture protocol before they can support it.

Window buffers preserve alpha through shm and dma-buf while output captures remain opaque.
Closure or failure clears or stops the preview until the target changes or the node hides and
shows again; output topology changes cannot revive a closed window whose address may be reused.

Amends ADR-0248's deferred window capture, decision 3's retry trigger and the dma-buf amendment's
opaque-alpha import rule. The existing dma-buf double buffer remains shared by both targets.

Amendment, ADR-0433: sway, mango and niri windows are captured too, and none while the session is locked.

## 0299. An idle threshold resume reports its cause, distinguishing input from inhibitors

Amends ADR-0032 and ADR-0139.

A held logind inhibitor stops idle events by closing the ADR-0139 gate and sending `Resumed` for
announced idle thresholds. That undims an already-idle screen when a film or backup starts, but
sent the same resume event as physical input. Lua configs wake display power on resume, which powered
monitors on in an empty room whenever an inhibitor was taken. Checking `mantle.idle.inhibited`
inside the callback raced: the gate frame crossed the socket before the inhibitor list was queried
over D-Bus and pushed in the state snapshot.

1. **`shared::IdleState::Resumed { cause: ResumeCause }` represents the wire invariant.** An invalid
   state (resumed without cause) cannot be constructed or deserialized; serde tags `state` and
   flattens into `shared::IdleEvent`. Existing Lua callbacks can ignore the new argument.
2. **Keep the two Wayland answers distinct.** On protocol v2, the regular listener's resume is
   `"activity"`: a compositor may count presence without input. The input-only listener's resume is
   `"input"`. Both stop an idle countdown, but only `"input"` proves input and should wake a dark
   display. The regular listener can answer before its twin, so one idle period may get both resumes.
   Protocol v1 has no input-only listener; its regular resume falls back to `"input"`, which cannot
   exclude compositor-specific activity.
3. **Keep an input wake pending after a non-input resume.** A logind block sends `"inhibitor"` for
   announced idle thresholds. Later input must still reach Lua during the hold or after release.
   The same applies after `"activity"`. Raw idle state remains separate so release replays `Idled`
   only for thresholds still idle. A second raw resume after input does not repeat callbacks.
4. **Hold the gate lock through each event send.** Otherwise a forwarder can observe `Idled`, then
   a logind task can send `"inhibitor"`, then the forwarder can send its stale `Idled`. Lua would
   restart its countdown during the hold.

## 0300. Shader `params` fill uniform arrays from one flat list

ADR-0253 capped a param at a `vec4`. A 256-bar visualizer then needs 64 named uniforms and a
64-way branch, since GLSL ES indexes only arrays at run time.

1. **A list of 1 to 4096 numbers.** The compiled uniform decides the shape, as it already decides
   the vector width: `float`, `vec2`-`vec4`, or an array of one, bound element after element. The
   cap bounds the parse; drivers refuse far smaller arrays at link time, logged as any link error.
2. **Flat, not nested.** `{ r, g, b, a, r, g, b, a }`, not `{ { r, g, b, a }, ... }`: one table per
   update, and the length check stays a count.
3. **A short list pads with zeros, a long one truncates,** logged once, as for vectors.

Rejected: `mat4` uniforms, which only pack an array; a data texture, which needs a sampler and an
upload path for a few hundred floats.

**Amends ADR-0253 decision 4.**

## 0301. Paint each surface at its compositor scale

Layout, input, blur and configured surface sizes remain in Wayland logical pixels. Each live
`wl_surface` gets its own paint scale; the output information published to Lua does not choose it.
When both fractional-scale and viewporter exist, Mantle uses the preferred scale in 120ths,
rounds each buffer edge halfway away from zero, keeps core buffer scale at one and sets the
viewport destination to the configured logical size. Without the pair, SCTK's per-surface integer
scale drives `wl_surface.set_buffer_scale` and the matching EGL buffer size on the same swap.
The first frame may paint at one until the compositor sends a preference, then repaints.

The display list is built in buffer pixels: one conversion in `build` scales every draw's
geometry, so paint never converts. Text is the exception, shaping once at logical size and
rasterizing glyphs at buffer scale; a shader's `size` uniform stays logical. A change of scale or
configured size invalidates the previous buffer's damage history. An async image may temporarily
draw a ready texture from the same file revision and paint treatment at another size; a cropped
cover texture also needs a matching box aspect ratio, and a blurred image gets none because its
blur radius is physical. That temporary draw cannot complete a
`retain` or transition and is pinned until the exact texture lands.

## 0302. Path arcs take centre and angles; subpaths are solid unless marked holes

`path` gains `A` with `points = { cx, cy, r, start, sweep }`, angles in degrees clockwise from +x.
A centre-and-sweep arc is what gauges, rings and pie slices compute from a value; SVG's endpoint
form needs flags and a radius fix-up for the same result. The letter collides with SVG's `A`;
icons ported from SVG already convert their commands, so the docs call out the difference. `A`
may begin a subpath, and inside one it joins the current point with a line, as canvas `arc`
does. Display scaling multiplies only its centre and radius. The painter lowers arcs to cubics
itself, at most one per quarter turn: femtovg's `arc` always opens with a line to its start, and
femtovg keeps the repeated point, which anti-aliasing draws as a spike.

Holes are explicit: `hole = true` on a subpath's first command. Every other subpath is forced
solid, so winding never decides the fill. Before this, femtovg kept each contour's winding under
the nonzero rule, and a reversed inner subpath cut a hole by accident. Rejected: an even-odd fill
option, which makes overlap, not intent, decide holes. Under nonzero winding a hole counts -1,
so a hole outside every solid subpath, or two holes overlapping inside one, paints again.

## 0303. Path commands tween only between matching layouts

`animate` tweens a `path`'s `commands` point by point when both lists have the same ops and `hole`
flags in the same order, and snaps otherwise, the rule every other shape change follows. Arc
angles interpolate like coordinates. Matching layouts are the config's job: resampling or
subdividing mismatched paths in the engine would guess at a correspondence the config knows.
Keyframes go through the same lerp, so a looping morph runs without Lua per frame.

A parsed path stores its ops and flags once, shared by every frame between two layouts, and its
numbers in one flat list, so a frame allocates one list. Every tweened property travels back to
its parser through the Lua property map; a path frame travels as one userdata holding the parsed
path, which the parser hands back without reading a table. Rebuilding a table per command made the
round trip 84% of the busy time with 24 morphing paths: 27% of a core, 6.3% without it.
`Animatable` is no longer `Copy`.

A spring hands a path no velocity when its target changes; it restarts still. `commands` is
paint-only, since a path's box comes from `width` and `height`.

## 0304. A repaint waits for a pending frame callback

While a surface has a frame callback requested and unanswered, a repaint asked for by a push,
keystroke or decode is deferred to that callback instead of drawn. The compositor shows at most one
frame per refresh, so a second swap in the same refresh is never seen: with a 30 Hz signal beside a
tween on a 60 Hz output, the renderer drew 72 frames a second, and the deferral brought it to 51,
halving swap time. Surfaces with no callback pending, which is every idle one, still paint on the
push (ADR-0124). A landed callback repaints a deferred surface even when no tween ticked, since the
tween may have ended before the push. A hidden surface whose callbacks the compositor holds back
shows its change when it is shown again, which is what the callback is for.

Rejected since: holding layout for the callback too. Wasted passes cost at most 0.3% of a refresh outside
drags and 5-6% in a drag at 1000 events a second; `on_drag` measures in the box on screen, so a held pass
moves a node twice as far; and a still surface would show input a refresh later.

## 0305. Snapshot revisions do not guard capability commands

Stop stamping snapshot revisions on commands. `expected_revision` was never checked, and a
capability-wide equality check would silently discard actions when an unrelated state field
changed. Commands have no rejection reply; some, including `process`, have no snapshot, while
others apply asynchronously after dispatch. Snapshots keep their revision, which the Supervisor's memory
report counts and the Renderer ignores. The authoritative generation check still guards which Renderer can send commands.

The Renderer sends zero in the legacy wire field, which the new Supervisor ignores. A running old
Supervisor can respawn the newly installed Renderer after a package upgrade and still requires
that field to decode its commands. Remove it only with a versioned handshake or a guaranteed
Supervisor restart on binary replacement.

Rejected: checking only future revisions. That validates an impossible claim but accepts stale
commands and leaves the field falsely suggesting optimistic concurrency. A future command that
needs compare-and-set must check at its state owner's apply point and return an explicit result.

## 0306. A named click target is a keyboard and accessibility control

`accessible_name` opts a node with `on_click` or `submit` into control focus. Text fields keep their
existing eligibility and use the name for speech. This avoids guessing whether a clickable card,
scrim or drag handle is a button. Tab walks eligible nodes in document order in the focused
surface and its shown popups; Shift+Tab reverses it. With fewer than two targets, Tab keeps the
plain field's `on_navigate` contract, so a single-field launcher still receives that key.
Accepted cost: a surface cannot both name two controls and keep Tab for its own `on_navigate`;
naming a launcher's result rows hands Tab to focus traversal. Add an opt-out that keeps Tab for
the field when a config needs both.

The engine outline is focus-visible: only Tab, Shift+Tab or an assistive-technology Focus or Click
action shows it, and a press, `autofocus` or `focus(name)` hides it, so a clicked or autofocused
search box shows no ring. `focus_ring = false` removes it from a node; `focused(name)` reports
focus within a node for config-drawn styles regardless of how focus arrived.

Enter, Space and assistive-technology Click run the existing click callback with a surface-local
rect and `"left"`, and `submit` still uses the native secure path. One retained `NodeId` identifies
the focus target across scene passes. A removed or hidden target loses focus before another key or
accessibility action can use it. A secure field remains native: the accessibility tree exposes a
password role and no value. Moving to a submit button retains the native buffer so Enter can
submit it; moving to another field scrubs it. While a button has focus, typed keys cannot append
to the retained password. Keyboard activation arms its real press serial for a popup grab; an
assistive-technology action has no Wayland serial and cannot authorize one.
Secure focus includes the node ID: two fields may share a destination, but their buffers,
cancel callbacks and displayed mask counts must remain separate.

The resolved scene builds one AccessKit tree per live Wayland surface. The Unix adapter publishes
it over AT-SPI; its background action callback queues a request for the Wayland turn, where Lua
and scene state live. The adapter receives a full tree on each changed scene or focus state.
This costs a traversal of a changed tree and keeps AT-SPI's retained copy in sync without a second
identity scheme. Idle turns avoid rebuilding tree updates.

The adapter is `accesskit_unix`, about 27 new crates. It runs its own `zbus` on `async-io` in a
background thread, beside the Supervisor's tokio `zbus`; the Renderer has no D-Bus stack to share.
A hand-written AT-SPI server would repeat AccessKit's tree-to-interface mapping.

## 0307. An unknown capability value is `nil`, not a sentinel

A capability field that can be unknown is an `Option` left out of the payload, so Lua reads `nil`.
This replaces `-1` in `temp_gpu`, Bluetooth `battery`, mpris `position` and `length` and the
keyboard backlight, and `0` in `ethernet_speed`, superseding the IDL sentinel in ADR-0035 and
ADR-0036. A sentinel inside the value's range passed a truthiness check and drew `-1%` or `-0:01`;
an optional field is marked `?` in the stubs, so LuaLS flags the unguarded read. Accepted cost:
arithmetic on an unguarded `nil` raises instead of drawing a wrong number. A real third state, such
as `toggle_state = -1` (indeterminate), is a value, not "unknown", and stays.

## 0308. Every level a config reads or sets is a percent

Volumes (`audio.volume`, `source_volume`, `apps[].volume`, mpris `volume`) and their setters use
`100` for 100%, the scale battery, brightness, backlight and sysinfo already used, so no config has
to remember which fields are fractions. Caps scale with it: output 150, input and per-app 100;
MPRIS takes any finite value >= 0. PipeWire and MPRIS stay fractional inside the Supervisor,
converted only at action decode and snapshot publish, where a reading is rounded to two decimals
so f32 noise (`30.000002`) never reaches Lua. `balance` (-1..1) is a position, not a level.
Accepted cost: every config doing volume arithmetic breaks once.

## 0309. `json.encode` reverses decode's mapping and raises on what JSON cannot hold

Amends ADR-0057 decision 4. Encoding goes through mlua's serde bridge into `serde_json::Value`.
A table whose keys are all positive integers is an array, so `{}` is `[]` and a hole is `null`,
mirroring decode; any other key makes an object, whose keys must be strings. Encode raises instead
of returning `nil, msg`: its input is config-authored, so a bad value is a bug, while decode reads
untrusted subprocess output. A pre-walk refuses what the bridge lets through: NaN and infinity,
which serde_json writes as `null`; nesting past the 127 levels decode reads; over 2^20 values, since
a table shared n levels deep expands 2^n times in native code no instruction hook stops; an array
more than half holes, which mlua allocates out to its highest index (`{[2^40]=1}`); and a decoded
array given a named key, which mlua's array metatable would silently drop. Rejected: encoding `{}` as an object,
which makes it ambiguous the other way, and a `json.null` sentinel, for ADR-0057's truthiness reason.

## 0310. Every engine-defined Lua enum is lowercase snake_case

Node, surface, animation and capability enums read and take lowercase snake_case: `"center"`,
`"fill"`, `"in_out_quad"`, `"on_demand"`, `"fully_charged"`, `"needs_attention"`. They mixed
PascalCase with lowercase, so an author could not guess a spelling; Lua's own strings (`"n"`,
`"*t"`, `"count"`) are lowercase. Easing names stay QML's curves (ADR-0151) in snake_case. Renderer
keywords derive the name from the Rust variant at compile time; capability enums use serde
`snake_case`, and each backend still parses its protocol's spelling (MPRIS `"Playing"`, SNI
`"NeedsAttention"`) at the boundary. Old spellings are refused, not aliased: the engine is 0.x and
an alias doubles every choice list. Kept: POSIX signal names (`"TERM"`), SVG path ops (`"M"`,
uppercase for absolute coordinates) and data such as codec and connector names. Tray `status`
became an enum with this change; an off-spec or missing status reads `"active"`.

## 0311. A spanned panel's omitted extent fills its root

On an axis anchored at both edges, an omitted panel `width`/`height` now fills the root node, as
window and lock roots fill their configured size. The compositor already allocates that axis
(`layer_extent_for` asks for `0`), so a content-sized root left the bar's `background`, blur,
handlers and `"fill"` children covering less than the surface, and every bar needed
`width = "fill"` as a workaround. Unspanned axes stay content sized, explicit sizes and
`max_width`/`max_height` keep their meaning, and departing children no longer raise an allocated
axis's minimum. Allocation is read once per pass from the anchor and kept for ticks. A config
wanting a narrow box inside a spanned panel sizes and paints a `child`; the change is breaking and
not aliased, since the engine is 0.x.

## 0312. A plain textfield owns its undo history and applies IME text on commit

Undo history lives beside the focused plain draft, bounded to 100 snapshots and 1 MiB, and clears on
submit, blur, keyboard leave, fresh autofocus and arming a secure field. text-input-v3 commits and
surrounding deletions apply on `done`; preedit is display-only and never reaches `on_change`, so a
config sees only text the user meant. While composing, the surrounding text sent to the IME leaves
out the range the preedit replaces. Escape or a pointer press discards uncommitted composition
rather than committing it, so a press lands on the committed draft. Secure fields stay off
text-input-v3 and keep end-only editing: an input method would see the draft. Ctrl+Z/Y fall back to
the physical key only when the keysym is not a Latin letter, so QWERTZ Ctrl+Y redoes rather than
undoes.

## 0313. `animate.move` offsets paint, not layout

A node with `animate.move` eases from its last painted position to its new solved rect as a paint
offset folded into its paint matrix. Layout, `geometry` and pointer callbacks report the destination
throughout, so siblings never shift twice and no Lua runs per frame; paint, hit testing, link and
caret picking, input regions, blur and damage follow the offset. The offset is relative to the
parent: a node whose ancestor also moves needs `move` on that ancestor too. A second layout change
starts from the painted position, including after a failed or vetoed pass. Scrolling does not start
a move, since the content moved with its parent; thawing a hidden subtree cancels one, since its old
rect is stale; an exit freezes at the painted position. Opt-in per node rather than on every child:
a move costs a frame clock until it settles, and matching relies on stable `id` or list `key`.

## 0314. Bluetooth PIN and passkey entry travels only as a native secret

`RequestPinCode` and `RequestPasskey` publish a `pairing_request` with a fresh numeric `id`, and the
answer arrives only through a masked field's `secure_submit` aimed at `bluetooth`/`pair` with `name
= id .. "/" .. mac`; `answer_pairing(mac, false)` can decline an entry request but never accept one.
The bytes never enter Lua, the supervisor matches both id and MAC against its one prompt slot, and
validates PIN (1-16 alphanumeric) and passkey (0-999999) before replying. A request is reserved in
that slot before its D-Bus property reads but stays unpublished and unanswerable until they finish,
so Cancel, Release or BlueZ owner loss during the wait cannot resurrect it, and a code display it
would replace comes back if the request is refused or cancelled. The agent registers as
`KeyboardDisplay`. zbus serializes the reply from an owned `String` (or `u32`) into its own message
buffer; neither is zeroized.

## 0315. Wi-Fi devices are named by interface and share one join

`network.wifi_devices` lists every Wi-Fi device keyed by its interface name; NM object paths stay
internal, since they change across NM restarts and mean nothing to a config. The flat scan and
connection fields and the original actions describe one device, the primary: the one holding the
default route, else an activated one, else the first; it is listed first and the rest keep their
order. Per-device actions take an id and refuse an unknown or removed one rather than retarget it.
Only one join (activation plus password prompt) exists at a time across devices, so the flat join
fields describe that join on whichever device it runs: a new join first stops the previous one as
`abort` does, then resolves, and an attempt id makes a superseded join's verdict a no-op. Per-device
joins would need a prompt slot per device and a way for a config to tell prompts apart, for a rare
case. A saved profile NM lists in the device's `AvailableConnections` wins; interface and MAC
matching is the fallback for hidden or out-of-range networks.

## 0316. Audio channels and UPower peripherals report device state, not requested state

Sinks and sources publish per-channel `volume` with an `index` and PipeWire `position`, and
`set_sink_channel_volume`/`set_source_channel_volume` write one channel. Published levels are what
PipeWire last reported, never what was asked, so a config cannot show a level the device refused; a
sink another client raised past the 150% cap reads its true level, and only the default sink is
pulled back. A channel write composes on the latest reported channels, as volume and mute writes do,
so two writes within one PipeWire round trip can compose on the same report. Channels are `nil`
until valid Props arrive, and an index names the current channel order. `battery.peripherals` lists
UPower devices outside the system supply keyed by object path; an enumerated device whose properties
cannot be read stays with its readings cleared. `percent` is published only when UPower's
`BatteryLevel` says the percentage is authoritative; otherwise `level` carries the coarse reading.
Peak metering needs a PipeWire stream per device and is left out.

## 0317. Images downscale through `fast_image_resize`, bilinear with alpha premultiplied

Every downscale (texture, freedesktop thumbnail, GIF frame, palette sample) went through `image`'s
`thumbnail`, single-threaded box sampling. `decode::downscale` runs `fast_image_resize`'s SIMD
bilinear filter in the decoded pixel type instead: a 3840x2160 JPEG scales to 2133x1200 in 8.5 ms
instead of 75.4 ms, and its max/mean error against an exact area average falls from 33/2.55 to
9.9/0.82 levels. A 4K RGBA PNG peaks 51 MB higher (156 against 105 MB) because alpha is
premultiplied into a source-size copy, still inside the 99.5 MB (`2 * need + 4wh`) the decode pool
charges it. With one wallpaper settled, Private_Dirty is unchanged, PSS is 1.6-1.9 MB
higher from clean binary pages, and the 6-13 MB peak goes back to the kernel; no thread or buffer
outlives a call. The release renderer grows by 2.78 MB because the crate builds every pixel type.

`only_u8x4` was rejected: it saves 2.4 MB of binary but scales only RGBA8, so a JPEG widened to
RGBA at source size first and peaks reached 177 MB at 4K and 313 MB at 6K, uncharged by the pool.

Thumbnail and palette sizes keep `thumbnail`'s fit-inside rounding (`fit_inside`), so cached
thumbnails keep their sizes; a texture now scales to exactly `stored_size`, where `thumbnail` could
come out a pixel narrower.

## 0318. Material 3 schemes come from `material-colors`; Score is ported

`palette.scheme` builds the 49 Material 3 roles with `material-colors` 0.5 (MIT or Apache-2.0, the
material-color-utilities port matugen uses), default features only, which add no other crates. One
scheme takes 0.5 ms in a debug build, so the call is synchronous. Schemes use spec 2021 on the
phone platform, the crate's default and matugen's.

`palette.score` is a 50-line port of upstream `Score.score` (4 picks, filtering on, `#4285F4`
fallback), checked against upstream's test vectors. The crate's own Score sits behind its
`quantize` feature, which adds ahash, getrandom and zerocopy, takes a private
`IndexMap<_, _, AHasher>` alias, and calls `unwrap_unchecked` on a `partial_cmp` that a NaN score
reaches. Cost: upstream Score fixes need a manual port. Mantle's median-cut quantizer stays, so
seeds can differ slightly from matugen's Celebi on the same wallpaper.

## 0319. `palette.quantize` runs Material's Celebi or Wu quantizer

Supersedes ADR-0249 item 3 (hand-written median cut) and updates ADR-0318. `palette.quantize`
runs `material-colors`' `QuantizerCelebi` (Wu, then WSMeans k-means in Lab), the quantizer matugen
and Google feed to Score, so a wallpaper gives matugen's seed. `opts.method = "wu"` runs Wu alone.
`depth` still means up to `2^depth` colours. Swatches stay `{ color, share }`, most common first,
ties broken by colour so the crate's hash order never shows. Wu returns a palette without counts,
so each distinct colour joins its nearest Wu entry in RGB to give `share`.

The crate's `quantize` feature adds ahash, zerocopy and getrandom, which ADR-0318 avoided; the
median cut's 108 lines go in exchange. `palette.score` now calls the crate's Score instead of
ADR-0318's port: `share`s scale to integer counts summing to about 1e9, which keeps their ratios to
1e-9 and leaves no count at 0, so upstream's `unwrap_unchecked` sort never meets a NaN. Naming the
map type it takes makes `ahash` and `indexmap` direct dependencies, both already built. Cost: Celebi takes 15 ms on a 128 px image in a debug build, on the call's own
thread, and existing configs get different swatches from the same image.

## 0320. Surfaces take `on_escape`, after any focused field that has a use for Escape

Escape reached Lua only through a focused `textfield` (ADR-0102), so a dialog or menu with the
keyboard and no field could not close on it. `panel`, `window` and `popup` take `on_escape()`;
`lock` does not.

1. **Once per press**, never on repeat or with Ctrl, and only while the surface or a popup under it
   has keyboard focus.
2. **A focused field keeps Escape** while it has text or a composition to clear, or an
   `on_cancel`. Otherwise the key reaches the surface, so "first Escape clears, second closes"
   needs no `on_cancel`. A secure field contributes only whether its buffer is empty.
3. **The innermost shown popup that declares it wins**, then outward to the focused surface;
   exactly one handler fires. It is resolved before the fields run, since `on_cancel` drops focus.

Rejected: a general `on_key(key, mods)`, which overlaps field editing, Tab/Enter/Space activation
and IME and needs a full precedence matrix, and widens what a secure field exposes. DOM-style
bubbling from the focused node, which needs a key-focus tree the engine does not have.

## 0321. A failed live pass keeps only the failing surfaces' prior trees

Amends ADR-0266 (outcome) and ADR-0265 (log level). ADR-0266 rejected the whole apply when any node
failed, so one out-of-range value froze every surface, their input, and the `mantle.rescue`
banner that would have shown the error: the rescue write re-marked the scene and rolled back too.

1. **Startup and dirty passes isolate per surface instance.** A failing instance returns to its
   prior tree, or has none if it never applied, before the lock veto runs, so the veto judges what
   stays on screen. The rest apply. Every instance failing, the budget running out or the veto
   refusing still rolls the whole pass back.
2. **Reload and `mantle check` stay atomic.** Trees from two evaluations never mix, since a
   discarded evaluation's signals would stay live in the kept trees, and check reports every
   error.
3. **Logged with `error!`**, deduplicated as ADR-0265 does. Rescue holds until a pass applies every
   surface; while a failure stands every mark re-resolves the whole scene (ADR-0244 item 4).

Rejected for now: dropping only the bad property with its default, as CSS drops an invalid
declaration. It touches every `Field::read`, needs a side channel so check and rescue still see the
error, and must pin memo hits so a substituted node keeps re-resolving; it is the next slice.
Per-node freezing: a frozen subtree inside a re-solved parent breaks taffy wiring and leavers
(ADR-0266 decision 2).

## 0322. Paint draws at the axis coordinates Parley shaped at, and `text.font_variations` sets them

Amends ADR-0211 item 6. `text.font_variations` maps OpenType axis tags to numbers
(`{ FILL = 1, opsz = 24 }`) and reaches Parley as `FontVariations` after the `wght` derived from
`font_weight`, so an explicit `wght` wins, as with CSS `font-variation-settings`. Each
`ShapeResult` carries every run's normalized coordinates (`Run::normalized_coords`) and
`Glyph.coords` indexes them; `TextPainter` hands that slice to `fill_glyph_run`. This replaces the
painter's own `wght` derivation: two derivations could disagree (synthesized `slnt`, user axes)
and draw outlines at one instance with advances from another. Clamping and unknown axes are left to
read-fonts, as CSS leaves them to the font. Every cache before the atlas keys on the axes (shape
memo, line cache, solver memo, `Draw::Text`); femtovg's atlas already keys on a hash of the coords.

Rejected: re-deriving coords in the painter (a second source of truth); a per-glyph `Arc<[i16]>`
(`Glyph` stops being `Copy`). Axes snap under `animate`: the `Fields` tween knows only fixed key
sets.

## 0323. Each plain textfield keeps its own draft, and Lua may replace it

Supersedes the single-draft consequence of ADR-0108.

1. **One draft per plain field**, keyed by surface and node, beside the focused one. Leaving a
   field for another parks its non-empty text and selection; returning restores them, and an
   unfocused field paints its parked draft. Undo history and IME composition still end on
   leaving. A draft goes when its node or surface does. Secure drafts are never parked.
2. **`focus_target(name):set_text(text)`** replaces the draft of every visible plain field bound
   to that name, so per-output copies of a panel agree. It applies when the calling callback
   returns, calls no `on_change`, takes at most 64 KiB without control characters, and never
   reaches a `secure_submit` field.

Rejected: a declarative `text` property, which would need a rule for reconciling it with what the
user types; firing `on_change` on a set, which loops a config that mirrors the field into a signal.

## 0324. A live pass drops an invalid property value for its default

Amends ADR-0068 (a bad value fails the pass) and ADR-0321 (its rejected CSS option, reload, and
output size).

1. **Dropped, not failed.** In a startup or dirty pass, a value its property rows refuse is removed
   after signal resolution and before tweens retarget, when the default reads cleanly. The node
   reads the default, nothing animates toward the bad value, and the rest applies. The error keeps
   its path, logs, and holds rescue like a failure.
2. **Still a failure**, isolated per instance as ADR-0321 says: rows with no default,
   `child`/`children` (the default would empty the node), `secure_submit` (failing closed, so no
   plain field ever receives a password), raw and structural rows, raising getters, and
   cross-property errors.
3. **Reload and `mantle check` stay strict.** The atomic path installs no drop list, so a reload's
   outcome is what check reports, and a refused reload keeps the known-good shell.
4. **Pinned while it stands.** A node or list item that dropped a value is never kept by its memo,
   so every whole-scene pass (ADR-0244 item 4) reports it until it is fixed. A hidden ancestor's
   frozen subtree is not walked, so a value dropped under it stops reporting while it is hidden.
5. **A failed instance keeps the tree solved at its old size** after an output resize until a pass
   applies it; re-solving it would need the getters that just failed.

Rejected: substituting the default inside `Field::read`, which left the bad value in the property
map for ticks, input and tween targets to read again. Cost: a resolved node validates each value
that differs from its retained one a second time.

## 0325. An ancestor's clip stays in the ancestor's space under a child's transform

Replaces the movement-only offset in `layout/paint/build.rs` and `layout/region.rs`.

1. **Mapped back, not carried along.** A transformed node's group matrix moves everything inside
   it, so the ancestors' clip enters the group through the inverse of that matrix, in paint and in
   blur regions alike. A child that translates, scales or rotates past a clipping parent is cut at
   the parent's box, as hit testing already treated it.
2. **Overflow by transform is opt-in.** Hover scale-ups, overshooting easings and slide-outs that
   should spill set `clip = "none"` on the parent; the docs' own examples did. Superseded by
   ADR-0328: boxes no longer clip by default, so overflow is the default and cutting is opt-in.
3. **Exact at the edge.** The group command keeps the outer clip, and the canvas intersects each
   scissor inside the group with it, so a child scaled 6x is cut on the parent's pixel edge. The
   clip mapped into the group stays for culling and layer bounds, rounded out to whole pixels.
4. **Bounding box where the scissor cannot follow.** A layer, offscreen or shader draw inside a
   group gets only the rounded mapped clip, and a rotated child is cut by the bounds of the
   parent's box in its own space.

Rejected: rounding the mapped clip alone, which let a fractional slide leak 1px and a 6x scale
leak 6px past the edge. Cost: configs that relied on the old spill change appearance until they
opt out, and each scissor change inside a group adds a canvas save and restore.

## 0326. A wheel notch eases a scroll offset that the signal reports as drawn

Amends ADR-0069 decisions 4 and 6 and the main-loop order of ADR-0145.

1. **Opt-in, engine-owned.** `animate.scroll` on a scrolling container (a duration, an eased entry
   or a `spring`; `keyframes` are refused) makes each wheel notch add to a target held as the
   container's `scroll` tween, clamped to the room the last layout measured. A later notch
   retargets from the drawn offset. Touchpad deltas follow the finger: they write at once and stop
   a run.
2. **The signal is the drawn offset.** Each frame-callback turn advances scroll runs before the
   pass. Containers read only by `scroll` slots move in place (ADR-0274); a Lua reader costs one
   evaluation per frame and lays out from the offset that frame draws.
3. **The wheel clamps its write.** Without `animate.scroll` the write is clamped to the last
   measured room, so a getter runs once per wheel event at an end; the follow-up pass that
   re-resolves readers of a clamped offset runs only when content resized in the same turn.
4. **One offset per signal.** A signal scrolling two containers with different extents follows
   the first holder's run.
5. **`:reveal` eases too.** Under `animate.scroll` it retargets the run to the least move from its
   target that shows the child, clamped like a notch; without the entry it places the offset at once.
6. **Kept to the room.** Each frame clamps the run's offset to the container's current room, so an
   overshooting curve or content that shrank mid-run never reports past the drawn offset. A notch
   counts from the target clamped to the room; content that grows does not move the target.
7. **Only whole notches ease.** A high-resolution wheel's fractions of 120 apply at once, like
   touchpad pixels. A write that is not the run's own (`reset_on_close`) jumps and stops every run
   on the signal, hidden containers included.
8. **Hidden runs freeze.** Being time-based, a run in a hidden container finishes on the first
   frame after it shows; that frame's pass draws the old offset once.
9. **`:scroll_to` and `:scroll_by` request like `:reveal`.** One pending request per signal (a
   reveal, an offset or a delta) is consumed by the next pass; under `animate.scroll` it retargets
   the run, clamped to the room, otherwise it places the offset at once. `:scroll_by` adds to the
   run's target, as a notch does, because the signal reads the drawn offset and
   `scroll_to(get() + step)` falls short mid-run. A pending `:scroll_by` adds to a pending
   `:scroll_to` or `:scroll_by`; otherwise the last request wins. A request waits for its
   container to be shown, a hidden one in any surface or output instance included. `reset_on_close`
   drops it, and so does the pass that finds no container in any surface holding the signal,
   reloads included; the check runs after the pass, so a request made in the same turn as the area
   it scrolls is consumed first. Merging is unclamped: `:scroll_to(900)`
   then `:scroll_by(-50)` in one turn asks for 850, clamped once at the pass.

Rejected: easing in Lua from a timer, which re-runs the config per frame for a visual the engine
owns, and advancing runs in the tick for the next pass to read, which draws readers a frame behind
and needs an extra wake. Cost: a reader of an eased offset re-evaluates every frame of the run.

## 0327. A signal nested in a property table resolves with its property

Amends ADR-0044 §1 and ADR-0145 §1, and the refusal in `layout/node/input.rs`.

1. **One walk, before the parsers.** `resolve_properties` walks each non-raw table value's raw
   entries, at most 8 deep, and replaces every table on a path to a signal with a copy holding the
   signals' values; nil omits the key. Signal-free tables are shared, and a table reached twice is
   walked once. Parsers, ticks and memos see plain data.
2. **Settled like a top-level signal.** `settle_property_signals` runs the same walk, so a nested
   `computed` whose output did not change keeps its node (ADR-0270).
3. **Still refused:** structural and raw rows, `child`/`children`, list inputs, tables with a
   metatable, anything deeper than the walk, and a signal inside a signal's result. Resolution
   stays exactly once.
4. **A changed nested field is a changed target:** `animate` retargets the whole value from what
   is on screen, and a bad nested value drops the whole property (ADR-0324).
5. **Stubs spell each property-shape field `T|Bound`.** `Rect`, also handed to callbacks, stays
   plain.
6. **No holes.** A signal inside an array that reads nil is refused by its path rather than
   compacted, since a hole would shift every later entry.
7. **Signal-free tables are scanned once per declaration.** A raw scan that allocates nothing
   finds them, and the resolve memo keeps its verdict while the declaration holds, so a re-resolve
   skips it (about 4.4 µs for a five-table node with a gradient). A signal put into a cached
   signal-free table in place is not read; its parser refuses it. The scan's ceiling is mlua's
   per-value conversion (~70 ns); the upgrade is a raw `lua_next` scan.

Rejected: resolving in each parser, which would read signals during ticks, outside read tracking,
and once per parse; and opting in row by row, a second rule for a cost paid only on resolve misses.
Cost: one raw scan per table-valued property on a resolve miss, and one table copy per resolve for
a property holding a signal, which ADR-0324 then validates again.

## 0328. `clip` defaults to `"none"` except on a scroll viewport and a surface

Replaces ADR-0257 item 1 and amends ADR-0325 item 2.

1. **A box cuts only when it says so,** as CSS `overflow: visible`: children, their shadows and
   their transforms paint and take the pointer past a box with no `clip`.
2. **Two kinds still cut by default.** A `row`, `column` or `list` with a `scroll` signal must hide
   what it scrolled out; a surface's buffer cuts anyway, and its box keeps commands, damage and
   layers inside it. A declared `clip` is kept as written, `"none"` on a scroll container included.
3. **One place decides.** `ClipShape::of` sets the default; paint, hit testing and blur regions
   all read it through `clips_children`, which also cuts a box with a `mask` in all three.
4. **Input regions stay small.** An unclipped solid box claims its box plus only the descendant
   rects that stick out of it.

Rejected: keeping `"box"` (ADR-0257), which made every shadow, focus ring, scale-up and overshoot
need a `clip = "none"` wrapper. Cost: configs that relied on the implicit cut, such as a ripple in
a button or long text in a fixed-width box, add `clip = "box"`.

## 0329. A keyframe segment can spring, in real time, and still lands on its frame

Amends ADR-0154, which refused `spring` beside `keyframes`: a looping motion with a springy settle
per step needed a Bezier fitted to the spring.

1. **Spelling.** `spring` beside `keyframes`, or on one frame, replaces `easing` for those
   segments; both on one entry or frame is refused. Without `keyframes` a spring keeps ADR-0154's
   rules: no `duration`, no `loops`.
2. **Real time, bounded by the step.** A segment runs `Spring::at` from rest in seconds since it
   began, so `stiffness` and `damping` mean what they do on a plain spring. The next frame starts
   at the segment's end; a spring still ringing jumps the rest of the way, so the docs ask for a
   `duration` of at least the settle time.
3. **No new state.** `Sequence::at` stays a pure function of elapsed time, so loops stay periodic
   and nothing carries across reconciliation (ADR-0152). Overshoot passes the same range clamp as
   `out_back`.

Rejected: stretching the spring to the step, which avoids the jump but ties the ringing frequency
to `duration`; and a spring `Easing` variant, which would leak spring easing into plain tweens,
`move` and `exit` (ADR-0154 decision 4). Not built: velocity carried across segments.

## 0330. A textfield's `initial_text` seeds its draft once, when the field enters the tree

Builds on ADR-0323.

1. **Seeded at creation, not when empty.** A plain field's draft takes `initial_text` (string or
   signal, read then) when its node enters the tree; a changed `id` or `key`, or leaving and
   returning, is a new node and seeds again. Later changes are ignored, and a field emptied by
   Enter, Escape or `set_text("")` stays empty. The read does not subscribe (`signal::untracked`),
   so a field's own `on_change` writing the seed per keystroke never re-resolves it.
2. **`set_text`'s path.** `max_length` cut, caret at the end, no undo history, no `on_change`.
   Hidden, disabled and per-output instances each get a seed; one for a surface not yet live waits
   for it. `secure_submit` refuses a seed, so a secret never sits in Lua.
3. **One `autofocus` rule.** Arming resets the draft to the seed's value at that moment (`""`
   when unset) through `set_text`'s path, then calls `on_change` with it; a parked draft never
   comes back.

Rejected: a live two-way `text` binding, which round-trips Lua and a resolve pass per keystroke,
fights caret and IME composition, and needs a rule for reconciling Lua's value with typing
(ADR-0323). The seed is uncontrolled like HTML `defaultValue`; `set_text` pushes. Also rejected:
seeding whenever the draft is empty, which refills a field the user just cleared.

## 0331. One `shadows` list replaces the four `shadow_*` properties

1. **One spelling.** `shadows = { { color, blur, offset = { x, y }, spread }, ... }` is the only
   drop shadow, as CSS `box-shadow: a, b`: the first layer draws on top, each field binds on its
   own, and one shadow is `shadows = { { blur = 8 } }`. `shadow_color`, `shadow_blur`,
   `shadow_offset` and `shadow_spread` are gone and get the unknown-property error.
2. **Same rules per layer.** Ranges and defaults are the old properties'; a layer draws when its
   alpha is above 0 and it sets a blur, offset or spread.
3. **Tweens pair layers.** `animate.shadows` tweens layer by layer; a layer only one side has fades
   in or out at its own geometry.

Rejected: keeping both spellings beside each other, numbered properties (`shadow2_*`), and a fixed
`[Shadow; 8]` to keep `Effect` `Copy`, which copies 8 layers per node for the usual zero or one.
Ceiling: 8 layers (`MAX_SHADOWS`); a spring retargeted mid-flight restarts from rest, since a list
carries no per-layer velocity. Cost: breaking for every config that set a shadow.

## 0332. A `path` trims to a fixed x band, and `shift` moves its geometry through it

A length trim travels with the geometry, so scrolling a shape with `translate` moves its trimmed
ends too, and an enclosing clip box cuts them flat with no caps.

1. **`trim_axis = "x"`** reads `trim_start` and `trim_end` as fractions of the node's width. The
   stroke keeps what lies inside that band, cut exactly where each segment's x crosses an edge, so
   `stroke_cap` applies at every cut end. Fill stays untrimmed. At 0..1 it still cuts to the box.
2. **`shift`** offsets the geometry inside the node before trimming and stroking; the box, the band
   and the fill gradient stay put. It is paint-only and tweens and loops like `translate`.

Rejected: a `phase` or period property, which gives the engine a notion of periodic paths when a
wave is one shape among many; reusing `translate`, which moves the band with the box. Ceiling: x
only; a y band or a rectangular window would extend `trim_axis`.

## 0333. One `effect` table holds a node's pixel filters

1. **Shape.** `content_blur` and `backdrop_blur` become `effect = { blur, backdrop = { blur } }`,
   as CSS `filter` beside `backdrop-filter`. The nesting leaves room for colour adjustments at both
   levels and a top-level `shader`.
2. **Fixed order,** whatever order the table lists: backdrop filters read what the surface painted
   below the node, the node paints, a shader then `blur` filter its own subtree. Ranges, clipping
   and cost stay as ADR-0254, ADR-0256 and ADR-0262 set them.
3. **`backdrop` is for box kinds.** A leaf kind refuses it naming `effect.backdrop`; a property row
   has no per-key kind, so the check sits in resolution.
4. **Bindable and tweened per leaf** (ADR-0327); `animate.effect` is paint-only.

Rejected: flat properties, which grow by one per filter and level; a flat `effect.backdrop_blur`,
which leaves no room for per-level colour filters. Breaking, pre-1.0.

## 0334. `effect` carries CSS colour filters at both levels

Amends ADR-0333.

1. **Keys.** `effect` and `effect.backdrop` each take `saturate`, `brightness` and `contrast` beside
   `blur`: factors in `[0, 8]`, default `1`. Past 8 `saturate` and `contrast` have clipped every
   channel, and a cap bounds the tween.
2. **CSS semantics and order.** The Filter Effects formulas on straight sRGB, as CSS's shorthands
   and the engine's buffers are. Within a level: blur, `saturate`, `brightness`, `contrast`, each
   clamped to [0, 1]; the backdrop level runs first (ADR-0333).
3. **No new pass.** Three uniforms in the Gaussian pass that writes the blur target (ADR-0262); with
   blur 0 it is one sigma-0 read. A backdrop with only a colour filter still emits `Draw::Backdrop`,
   so its read area and damage expansion are ADR-0256's. All factors at `1` cost nothing.
4. **Tween.** A missing key reads its off value: `0` for a blur, `1` for a colour filter.

Rejected: one folded 4x5 matrix, which cannot clamp between stages as CSS does; linear-light
filtering, which differs from every browser; a separate pass, a full-size read and write per glass.

## 0335. `corner_smoothing` gives continuous corners on one shared outline

1. **Figma's model.** `corner_smoothing` in `[0, 1]` beside `radius`, after Figma's corner
   smoothing (Apple's continuous corners; the figma-squircle math, no dependency). A corner spreads
   to `(1 + s) * r` along each side, cut to the side's share with the radius kept. `"scoop"` with
   smoothing is refused.
2. **One outline.** `Radii` carries the smoothing to every consumer: fill, border, clip, mask,
   backdrop, image and blur regions. At 0 the old circular paths run unchanged.
3. **Approximations.** The shader SDF is a superellipse through each corner's endpoints and
   diagonal midpoint, exact at 0; box-mode shadows keep the mean radius; a border's inner edge is
   the outer curve scaled to the inner radii. Hit testing was never radius-aware and stays so.

Rejected: CSS `corner-shape: superellipse(k)`, since authors bring Figma and Apple values (0.6 on
iOS) and it would be a second scalar meaning for the same corner.

## 0336. `effect.shader` runs a config's fragment shader over a node's painted subtree

Amends ADR-0333 decision 1, ADR-0253's "still rejected" line and ADR-0184 decision 1's rejection of
a shader over a subtree. The roadmap's won't-do row now covers only the desktop behind a surface.

1. **Shape.** `effect = { shader = { source, input = "content", params, padding } }`: `source`
   absolute (ADR-0184), `params` as ADR-0253 decision 4, `padding` logical px in [0, 512].
   `input` takes only `"content"`, the node's painted subtree.
2. **Why the old costs are paid now.** ADR-0184 rejected offscreen targets, clip interaction and
   undefined inputs; `Draw::Layer` already owns the offscreen (ADR-0254, ADR-0258), the subtree is
   the one defined input, and the layer's clip and damage cover its reach.
3. **Order.** After the node paints, before `blur`, colour filters and content-mode shadows, which
   see the program's output. Cost: one full quad into a pooled scratch of the layer's size.
4. **Contract.** A third prelude variant: `u_input`, `u_input_rect`, `mantle_input(uv)` in box
   coordinates, `u_size`, and `mantle_sdf(p)`, the signed distance to the outline (ADR-0335,
   approximate when smoothed). No engine epilogue: the content already carries opacity, and cutting
   to the outline is the program's choice.
5. **`padding`** grows the layer's clip, damage and cull, cut by clipping ancestors like a shadow.
6. **Reload and failure.** The layer carries the file version and `params`, so a save or a uniform
   change repaints. A failed build logs once per revision and leaves the node as painted.
7. **Not tweened, except `progress`.** The shader table snaps; blur and colour filters still tween.
   Amended: `effect.shader.progress` is `u_progress`, tweens and keyframes like `blur`, clamped to
   the shader node's [-8192, 8192]; `source`, `params`, `images` and `padding` still snap.

Rejected: a `shader` node with a child input, which cannot read a sibling's pixels and repeats the
layer's offscreen; reading the desktop, which the compositor owns.
Amended by #117: decision 4's "the content already carries opacity" is reversed. The subtree draws
into the layer unfaded and the program's output is composited once at the node's opacity times its
ancestors', so alpha a shader adds (an outline, a glow) fades too, and overlapping children fade as
one group. When the layer cannot get an offscreen target (ADR-0393) the fallback paints the subtree
at that opacity through global alpha; ponytail: GL-stage draws there (a `shader` node, an image
mid-dissolve, a backdrop shader) stay unfaded, upgrade path is multiplying the fade into their run's
alpha.

## 0337. A `toplevel(id)` handle moves, resizes and opens the menu of a window the app frames itself

Mantle is a UI library for apps, not a compositor: an app that draws its own frame needs
interactive move, resize and the window menu, and nothing more.

1. **Handle.** `toplevel(id)` is userdata like `focus_target`: `:move()`, `:resize(edge)` with eight
   edge names, and `:show_menu()` at the press position. Methods queue; the app drains them after
   the press-time callbacks.
2. **Press serial only.** Compositors check these against the press serial (smithay's
   `has_grab`), and `on_click` fires on release. A request goes out only from `on_press` or an
   `on_drag` "start", with the armed serial, on the window that was pressed; anything else warns and
   sends nothing, like a refused popup grab.
3. **`on_press(rect, button, pointer)`** fires at press for any button, innermost handler first,
   skipped on textfields like `on_click`.
4. **The compositor takes the pointer.** No release may follow a move or resize, so the engine
   ends a held drag (`on_drag` gets one "end") and clears its press state: `on_click` does not fire.
5. **No minimize, maximize or fullscreen.** Those are compositor policy; its own bindings cover them.

## 0338. `homogeneous` is a grid of equal slots sized by a pre-pass

1. **Equal slots.** `homogeneous = true` on a `row` or `column` lays its children out as one grid
   track each along the main axis. Content-sized, every track's minimum is the largest child's
   margin box, measured at max-content by a `fit_slots` pre-pass before the solve; sized, the
   tracks are `minmax(0, 1fr)` equal shares.
2. **Children keep their own sizes.** Content and `"fill"` children fill their slot minus margins;
   a pixel-sized child keeps its size at the slot's start.
3. **Why the pre-pass.** A content-sized grid of plain `1fr` tracks drops item margins
   (DioxusLabs/taffy#1177), and flex cannot keep slots equal once a child has min or max sizes.
   Each measured child is marked dirty afterwards so the real solve re-places it, and a clean tree
   skips the pre-pass, so an unchanged tree is not re-solved.

## 0339. `wrap` is flex-wrap, and `wrap` with `homogeneous` is a fixed-slot grid

1. **Flex-wrap.** `wrap = true` on a `row` or `column` breaks children onto new lines at the
   main-axis size. `spacing` gaps a line, `line_spacing` gaps lines, `align_*` packs each line,
   and the cross size grows with the line count. A `"fill"` child counts as zero when lines break,
   then takes what its line leaves.
2. **With `homogeneous`**, tracks are `repeat(auto-fill, slot)`: every cell is the largest child's
   size across all lines. Taffy's auto-fill gives one track when the size is indefinite, so this
   needs a main-axis bound; plain `wrap` without one is a single line, as CSS.
3. **Refused with `scroll`,** whose extent assumes one main-axis line. A `list` takes neither.

## 0340. A textfield shares `text`'s typeface rows, and `caret` is one table

1. **Typeface parity.** `font`, `font_size`, `line_height`, `letter_spacing`, `font_weight`,
   `italic`, `font_variations`, `foreground` and `text_align` form one `typeface` group for `text`
   and `textfield`, so both kinds read one row each. A field's draft, placeholder, mask, caret
   position, press and IME rectangle all use the same face.
2. **`caret = { color, width, height, radius }`** replaces `caret_color`: `color` defaults to
   `foreground`, `width` to a sixteenth of `font_size` (at least 1 px), `height` to the whole line,
   `radius` to 0. A `height` of 1 or less is a fraction of the line height; the bar centres on the
   line. Paint-only, it snaps under `animate`; the width also feeds the line's slide.

Rejected: four `caret_*` properties, which crowd the field and leave `caret_color` beside them.
Breaking, pre-1.0.

## 0341. `mantle input` injects through the real input handlers

Testing a running config needs synthetic input. A parallel dispatch to Lua would drift from real
behaviour; compositor-level injection (virtual pointer, uinput) would reach other clients.

1. **One instance, one core.** The renderer feeds injected steps to the same `pointer_event` and
   `apply_key` that real events call; `type` takes the IME-commit path, so `max_length` and
   `on_change` apply. Focus and modifiers are swapped in for one event and restored; the real
   cursor, focus and clipboard are untouched.
2. **No secrets.** Refused: a lock surface, a press on a masked field or `submit` node, any key
   while a secure field holds focus, and Ctrl+C/Ctrl+V.
3. **No compositor serial.** An injected press arms none and clears a stale one, so popup grabs and
   `toplevel` requests warn and do nothing.

Trade-offs: a request stops at its first refused step after running the earlier ones; only ctrl
and shift modifiers. The App-level paths have no unit test until `App` has a compositor-free harness.

Amendment: `leave` is the pointer's Leave for one surface. It writes hover off, ends `on_drag` and
clears `armed` through `pointer_left_destroyed_surface`. Other injected pointer state stays until
`leave` or real motion. Injection restores focus it moved off another surface, unless it focused a
field of its own, since one field holds focus at a time. `alt` and `super` read as not held.

## 0342. `on_key` bubbles from the focused node to the surface and replaces `on_navigate`

1. **Bubbling.** `on_key(key)` on any node or surface hears `{ name, text, modifiers, repeat }`,
   `name` being the xkb keysym name. A key goes to the focused node, each ancestor, then the
   surface root; `true` stops it. Tab moves focus first.
2. **Fields pass what they don't edit.** A plain textfield takes its editing keys and lets the rest
   bubble; its own `on_key` hears the keys `on_navigate` did, so `on_navigate` is removed.
3. **Focus needs a name.** A node with `on_key` is focusable only with an `accessible_name`, the
   rule `on_click` and `submit` already follow, so no unlabeled control reaches a screen reader.
4. **Secrets stay out of Lua.** Nothing is heard while a `secure_submit` field is armed.
5. **`textfield.escape`:** `"clear"` (default) empties the draft, `"blur"` keeps it and leaves,
   `"pass"` keeps text and focus and lets Escape bubble to `on_key` and `on_escape`. A secure field
   always scrubs and stays armed.

Breaking: `on_navigate` becomes `on_key`. Arrows repeat only when an `on_key` on the path hears them.

## 0343. `background` takes a list of layers, first on top

1. **Order.** One fill, or up to 16 layers first on top, as CSS multiple backgrounds and `shadows`.
   The canvas draws them bottom-up through the one box path, so radius, smoothing, scoop and the
   border inset apply to each. `{}` is no background.
2. **Single value kept.** A colour or gradient stays valid, as `radius` takes a number or a table: a
   table is a list when it has array entries or none, else a gradient.
3. **Table-form layer.** `{ fill = <colour|gradient> }` gives a later per-layer key a place; only
   `fill` is accepted.
4. **Normal compositing.** A box is opaque when any colour layer is; that holds only under normal
   blend. Colour layers tween by index, a layer one side lacks fades, gradients snap.

Rejected: a separate `backgrounds` key, a second spelling of one feature.

## 0344. `inset = true` on a `shadows` layer is CSS `box-shadow: inset`

Amends ADR-0331.

1. **Same keys, split path.** An inset layer takes `color`, `blur`, `offset` and `spread` with the
   outer defaults. `parse_effect` keeps outer layers on their path and moves inset ones to
   `Effect.inset`, drawn as `Draw::InsetShadow` over the padding box: after every background layer,
   before the children and the border, with no offscreen.
2. **Shape.** The padding box path, smoothing included, clips the shade; the paint is an inverted
   box gradient whose hole is the box moved by `offset` and shrunk by `spread`.
3. **Limits.** `shadow_mode = "content"` or a non-box kind with an inset layer is an error. The cap
   rises to 16 layers, inset and outer together. A tween pairing an inset layer with an outer one
   snaps to the target's.

Rejected: a separate `inset_shadows` list. Ceiling: the hole has one mean radius, so unequal
corners shade as a round hole; upgrade with a per-corner SDF shader.

## 0345. Input-written signals are written only while read

`pointer(name)` is written from the same hit path as `hover`, but it builds a Lua table per move.
The writer therefore asks the read tracker first (`is_read`: either an instance reads the cell
directly, or an instance reads a computed downstream of it). An unread cell stays nil and costs
no table, dirty mark, re-resolve or Lua call, and a stale value is reset to nil.

The cell does not store the position; it is derived from `pointer_at` and the current tree. After
any re-resolve, `refresh_hover_after_layout` writes the position, so a reader that appears under
a still pointer gets it one pass later. Equal coordinates are deduplicated, so this cannot loop.
Writes coalesce to one per surface per `pointer_frame` batch.

Signal-bound properties have no paint-only path, so a read cell re-resolves its reader instances
once per distinct position. Per-output instances share one cell per name, as with `hover`. Ceiling:
a node moved by a tween under a still pointer keeps its old value until the next motion. Upgrade
by refreshing after layout ticks too.

## 0346. A backdrop shader and `blend` read the surface through one copy

Amends ADR-0336 item 1 and ADR-0343 item 4.

1. **Read.** Two features read pixels: a backdrop shader (`effect.shader.input = "backdrop"`) and
   any non-normal `blend`. Both copy the surface's own pixels with ADR-0256's `read_target`, never
   the desktop. Both join `expand_backdrops`, seed a rounded clip and block layer caching.
2. **Backdrop shader.** It runs inside `Draw::Backdrop` from that one copy. `u_input` is the sharp
   copy, and `u_input_blurred` is the `effect.backdrop` frost, or the copy again when there is no
   frost. The output replaces the read area, `padding` included, the way the frost does through
   `replace()`, and node opacity mixes it with the original copy. A program returns
   `mantle_input(uv)` to leave a pixel unchanged, and must do so outside its outline. Source-over
   was rejected: it double-counted alpha on a translucent ground and let unrefracted ground show
   through. Box kinds only.
3. **Blend.** All 18 modes use the W3C formulas on premultiplied sRGB, plus Apple's plus-lighter
   and plus-darker as clamped sums, in one engine pass whose result replaces the copy. `"normal"`
   keeps the plain fill path and costs nothing.
4. **Where each blend applies.**
   - A node's blend comes after every filter and includes its shadows.
   - A background layer blends with the layers below it and the backdrop. This follows Figma, not
     CSS `background-blend-mode` isolation, so a glass layer can tint what is behind the box.
   - A shadow layer blends with what is under it.
5. **Opacity.** One opaque normal colour layer makes a box opaque, because a pixel blended over an
   opaque one stays opaque. A blended node is never opaque. `blend` snaps under `animate`.
6. **Cost.** Measured on a 400x300 box on Intel/Mesa: +0.13 ms per frame for a node blend and
   +0.20 ms for a blended layer.

Rejected: GL blend factors, which cover about 4 modes and are wrong over translucency; a second
copy for the blurred input. Ceilings: one pass per blended layer, not one fused pass per node; a
blended node's content-mode shadows blend apart from its content.

## 0347. `window.geometry_inset` grows the buffer around the window geometry

A client-decorated window draws its shadow and rounded corners outside its logical frame.

1. **Split.** The buffer is the configure size (the geometry) plus a per-edge inset.
   `xdg_surface.set_window_geometry(left, top, w, h)` names the frame. The `window` node fills the
   buffer, and the config places its frame with ordinary margin on a child that says `"fill"`. Configure sizes and
   `min_size`/`max_size` stay geometry sizes. Insets round to whole logical px, because the
   surface size and the request are both integers.
2. **No engine policy when maximized, fullscreen or tiled.** xdg-shell only advises dropping the
   shadow, so the engine does not zero the inset. A config binds it to `toplevel(id):state()`,
   per edge for tiling. An engine guess would remove that choice.
3. **Input.** The content-following input region (ADR-0038 d5, ADR-0109) is unchanged, so the band
   is click-through unless a config claims it with resize-handle nodes. A geometry-only region
   would forbid in-band handles. A whole-buffer region would swallow clicks meant for windows
   behind the shadow.

Cost: an inset change paints one frame at the new buffer size with the previous layout, as a
configure already does (ADR-0044 d2).

Amendment: a popup's anchor rect is measured from the parent's window geometry, so
`Placement::within_geometry_of` subtracts the parent window's rounded (left, top) inset.

## 0348. A box `outline` is one contour of size-relative points

`outline = { commands = {...} }` replaces a box's rounded rect with any shape: a popover with its
arrow, a speech bubble, a tab joined to its panel, or a bar that grows into a panel through a
neck. Fill, border, outer and inset shadows, the knockout, `effect.backdrop`, `effect.shader`'s
`mantle_sdf`, own clip, `behind_blur` and hit testing all follow it. A box without one keeps the
rounded-rect fast paths.

1. **One contour, not a union.** A stroke, an inset shadow or an inset border traced over
   overlapping sub-paths draws a seam across their join. A `corner` op instead places corner.rs's
   smoothed corner between the lines on either side of it. Turning the other way gives a concave
   fillet, and the `path` node gets the same op from the shared parser.
2. **Size-relative points.** Each coordinate is px, `"NN%"` of the box, or
   `{ from = edge|"NN%", px }`, resolved at paint and hit time. This was chosen over a Lua function
   of the size, which would run Lua on every frame of a resize or tween. Px and share are both
   linear, so a tween between a px point and a `%` point is exact at any size. `outline` tweens
   and springs like `path`, on the paint-only tick, and a structure mismatch snaps.
3. **Polygon SDF.** `mantle_sdf` is the distance to the contour cut every 3° of turn, up to 256
   points (`uniform vec4 mantle_outline[128]`), with a CPU mirror that hit testing uses. It is
   continuous, and its gradient bends at most 3° per vertex. Exact curve distance was rejected as
   far costlier per fragment; tolerance flattening bent tens of degrees on small fillets.
4. **Shadows.** The analytic box gradient fits only rounded rects. Outer shadows on an outline use
   the cached silhouette layer, with the knockout's 2px-clear edge. Inset shadows cast from one
   uncached offscreen per repaint.
5. **Refused:** an outline combined with `radius`, a scoop or `corner_smoothing`; per-edge border
   widths or colours; and anything that is not exactly one closed contour.

Ceiling: inset shadows on an outline are not cached; the upgrade is the layer cache's key.
`Radii` carries the outline, so every `box_path` consumer follows it without a second argument.

Amendment: paint fills an outline by the non-zero rule and hit testing uses the same (kurbo
`Shape::contains`); `mantle_sdf` stays even-odd, so a contour that crosses itself is unsupported.
Children are hit where paint cuts them: the box rect under `clip = "box"`, the contour under
`"rounded"`. Input regions claim the contour's strips, not its bounds. Shares cap at ±1600% and
placed coordinates clamp to ±8192, since femtovg, `kurbo::flatten` and the region scanline hang
on huge coordinates. The 3° SDF bound holds to about 8 corners, widening beyond to fit 256 points.

## 0349. `effect.backdrop.mask` fades the glass by crossfade

A node `mask` (ADR-0255) never reached the node's own glass (ADR-0256), which paints before the
body, so a soft scroll edge or a feathered panel could not be built. `effect.backdrop` takes
`mask`, with a node mask's `gradient` or `source` and `invert`; `node` is refused, since it needs a
child to lower. The key sits on `backdrop`, so node `mask` and the glass-inside-a-masked-parent
limit are unchanged.

1. **Crossfade, not variable sigma.** The glass (blur, tone and backdrop shader output) is masked
   in a scratch image through the node-mask path, then replaces the ground by its alpha:
   `ground * (1 - a*m) + glass * a*m`. At large sigma the faded band reads as a dissolve between
   sharp and blurred, not a blur radius falling to zero. A variable-sigma blur (a mip chain
   sampled by mask value) was rejected as a new GL pass per level for a difference visible only
   at large sigma; it is the upgrade path.
2. **Cost.** One extra scratch image and two fills per masked glass. If the scratch image cannot
   be allocated, the glass draws whole. The mask snaps under `animate`, as a node mask does.

Ceiling: the ground is cut by the masked glass's own alpha, so over a translucent ground some
sharp ground shows through where the frost is itself translucent.

## 0350. Workspace ids are opaque strings; `idx` becomes `number`

Hyprland gives named workspaces (`name:chat`) negative ids like `-1337`, and its dispatchers read
a negative number as a relative move. A `u64` id could neither list nor focus them, so they were
dropped (issue #1).

1. **Strings.** `WorkspaceEntry.id`, `active_workspace`, `focused_workspace`,
   `windows[].workspace_id` and the focus and move actions take strings a config only passes
   back. Each backend parses its own type; an unparsable id warns and does nothing. Window ids were
   already strings, and protocols such as `ext-workspace-v1` identify workspaces by handle.
2. **`number`, not `idx`.** `idx` mixed niri's position with Hyprland's number and saturated at
   255. `number` is what a keybind targets and is `nil` for a named workspace; list order is the
   position. Hyprland lists numbered workspaces first, then named ones by name.
3. **`name:` at action time.** For a negative id, Hyprland reads `j/workspaces` when the action
   runs and dispatches `name:<name>`, so a rename never leaves a stale selector. Cost: one socket
   read per such action.

Specials keep their own list (ADR-0119). On Hyprland a numbered workspace's id is its number, so
focusing an unlisted number still creates it.

Amendment: from Hyprland 0.57 a named workspace's id is `name:<address>`, which a rename leaves alone and which needs no read.

## 0351. Multiline is a `textfield` mode, and `submit_key` picks the submit chord

Notes, comment boxes and chat input need a field that wraps and takes newlines.

1. **A mode, not a node.** `multiline = true` on `textfield`, not a `textarea` kind. Draft
   lifetime, `focus_target`, `autofocus`, `set_text`, `max_length`, `disabled`, undo, selection,
   IME and `escape` already live on `textfield`; a second kind would duplicate or drift from them.
   `secure_submit` refuses `multiline`: a masked field would show the secret's line structure.
2. **The engine sizes it.** The draft lives in the Renderer (ADR-0108), so only the engine can
   measure it. The scene holds each multiline draft by node id, so a rebuilt or re-shown solver
   node measures it too. The field grows from `min_lines` to `max_lines` wrapped rows, then
   scrolls to keep the caret in view; the scroll lives on the node, so an unfocused field keeps
   it and the wheel reaches it. A draft change owes a pass only when the clamped row count changes.
3. **`submit_key = "ctrl+return" | "return"`.** A note wants Return for newlines; a chat box
   wants it to submit. `"ctrl+return"` (default) keeps Return for newlines; `"return"` submits on
   Return and leaves Shift+Return for the newline. `min_lines`, `max_lines` and `submit_key` are
   ignored on one line, like `text.max_lines` without `wrap`, so a config can set them always.

Ceilings: the whole draft re-wraps per key; a height change lands one pass after the edit; End at
a mid-word soft wrap lands on the next row until the caret carries an affinity.

## 0352. Compositor write actions run in order on one thread

Each write action (focus, move, close, workspace switch) opened its own request and raced the
others, so two quick actions could land in either order.

1. **One ordered thread.** Every niri and Hyprland write goes through one dispatch thread, in
   arrival order. Each request opens its own socket with a 2 s read/write timeout; Hyprland's
   named-workspace dispatch makes two requests, so up to 4 s.
2. **Cost.** A stalled compositor delays every later action by up to its timeout. Ordering was
   chosen over concurrency because actions on one window or workspace depend on the ones before.

## 0353. The polkit helper answers echo-on prompts with an empty line

Amends ADR-0028 decision 3 for polkit. The polkit agent fed `polkit-agent-helper-1` the one
captured password for every prompt, `PAM_PROMPT_ECHO_ON` included, so a stack asking a visible
question (a username, an OTP code) received the password.

1. **Echo-off gets the password; echo-on gets an empty line,** which fails the stack with
   AuthFailed. The lock's PAM worker already refuses echo-on prompts (ADR-0241); this matches it:
   the password goes only where the stack asked for a secret.
2. **Cost.** A polkit stack that needs a visible answer fails until the roadmap's multi-prompt
   relay lands.

## 0354. The Supervisor runs on one malloc arena and trims every 30 s

Reverses ADR-0127's rejection of arena limiting. That measured about 380 KiB on its own, which the
2026 sprint rig confirmed (-2.6 to -7.5% settled PSS); the gain comes from pairing it with a trim.
Freed chunks from tray pixmaps, app scans and audio rebuilds stayed in the arenas: settled PSS after
those scenarios was 15.8 to 16.8 MB, against 14.2 MB idle.

1. **`M_ARENA_MAX=1`, set first in `main()`.** Tokio's two workers otherwise each keep an arena of
   freed chunks that one trim per arena would have to reach.
2. **`malloc_trim(0)` every 30 s on a worker.** Settled PSS after the heavy scenarios: 13.5 to
   14.4 MB. Trimming every 5 s or 2 s after the last publish saved 0.1 to 0.4 MB more; the system
   capability publishes at 1 Hz, so the debounced trim fired about 22 times a minute, and both added
   5 to 10% idle wakeups.
3. **Cost.** A trim holds the one arena's lock, so other threads' allocations wait for it.

## 0355. Each compositor is one module behind a stateless `Compositor` trait

Supersedes ADR-0056 decision 1, which deferred a trait until a second implementation justified it.
With niri, Hyprland, sway and mango, a fifth compositor meant editing seven files and about 14
match arms, plus a hand-written "ignored" arm for every operation it lacked.

1. **One module per compositor** in `supervisor/src/compositor/`: its IPC, its one reader feeding
   `workspaces`, `windows` and keyboard layout, its layout parsing and its writes. The boundary is
   per compositor, not per capability, because one event stream feeds all three.
2. **`trait Compositor: Sync`** with zero-sized impls; `CompositorKind::backend()` is the only
   dispatch. Operations a compositor lacks (`toggle_special`, `set_maximized`, `move_window`,
   `switch_layout`) default to a logged no-op. Toggle-only compositors get the last published state
   as an argument, so the trait stays stateless.
3. **Cost.** One indirection, and the trait grows with each new window or workspace action. A new
   compositor is one module, one `PROBES` line and one `backend()` arm.

Amendment: a toggle-only compositor reads the live state on the write's own turn instead of taking the last published one as an argument; the trait stays stateless.

## 0356. The Supervisor catches terminating signals with an `SA_SIGINFO` handler, not `signalfd`

A Supervisor that died at 2026-10-11 07:24 left no log line: tokio caught only INT and TERM, so a
HUP or USR1 killed it silently, and tokio's handlers never name the sender.

1. **Caught:** HUP, INT, TERM, USR1, USR2, ALRM, VTALRM, PROF, IO, PWR. Each logs the signal and
   the sender's pid, uid and `/proc/<pid>/cmdline`, then shuts down the way TERM did. QUIT, ABRT
   and the other core-dumping signals keep their default, so a requested dump still lands.
2. **A handler, not `signalfd`.** `signalfd` needs the signals blocked in every thread, and std
   passes a blocked mask on to every child it spawns. A caught signal resets to default at `exec`,
   so `process.run` programs, the PAM worker and the Renderer start clean, including INT when the
   Supervisor itself started as a background job with INT ignored.
3. **The handler only writes** signal, pid and uid to a non-blocking pipe; a thread reads the
   sender's command line at once, before a short-lived `kill` exits.
4. **Cost.** Four `unsafe` blocks, and SIGKILL stays unobservable in-process; the Renderer logs
   whether its Supervisor still exists when the socket ends.

## 0357. Lua names say what the value is; one rename pass before 1.0

A name a config author reads wrong is a bug in the API. Renamed, no aliases: `mantle.files` to
`mantle.folders` (`.watched`), freeing `file` for file access; `mantle.system` to `mantle.clock`, as
ADR-0136 item 7 already called it; `battery.capacity` to `health`, beside `percent`;
`storage.files` to `contents`; list `source`/`itemfn` to `items`/`each`, since `source` is a file
path on `image` and `shader`; window `on_close` to `on_close_request`; `behind_blur` to
`compositor_blur`, beside `effect.backdrop.blur`; box `outline` to `shape` (and `mantle_outline*`
to `mantle_shape*`), since `ring` is CSS `outline`; `submit` to `submits_secure`, beside
`on_submit`. `persistent_table` takes one file `path`, not a directory and a name, so every `path`
in the API is a file. The internal `--detached` flag is gone: `detach_self` marks the child through
an environment variable the child removes at startup.

Rejected: popup `anchor` to `anchor_point` (`anchor` and `gravity` are xdg-positioner's words), and
taste-only renames (`itemfn` to `item` beside `items`, run `color`, `pointer`).

## 0358. The config VM reads and writes files off-thread (amends ADR-0048)

ADR-0048's ban stands: no `io`, no blocking call on the dispatch thread. `file.read` and
`file.write` run off it and answer by callback, like `palette.quantize`; this is the asynchronous
reader that entry left waiting for a caller (app colour templates). Paths are absolute or `~/`.
Reads take UTF-8 up to 8 MiB. One writer thread keeps writes to a path in call order; a write
equal to the file's bytes is skipped and reports `changed = false`, so a reload hook runs only on
a real change. Writes go through `shared::write_atomic`, which `persistent_table` saves share: it
replaces a symlink's target, not the link (stow-managed dotfiles), keeps the old mode and syncs
before the rename. A callback is dropped at an evaluation boundary; its write still lands.
`mantle check` runs both dry.

Rejected: engine-owned templates and reload hooks (policy; which apps and how they reload belong to
the config), and shipping app templates (matugen-themes keeps about 70).

## 0359. A capability's `:map` skips the pre-push `nil` instead of seeding defaults

Before a capability's first push, `cap:map(fn, before)` holds `before` (default `nil`) and never
calls `fn`. Seeding each capability with a default payload would draw a state nothing reported, a
`0%` battery or `muted = false`, the plausible-value problem ADR-0307 removed. `:get()`, `computed`
and `on_change`'s `previous` still see `nil`, so code that asks for "unknown" keeps it. Cost: a
`visible` map needs an explicit `false`, since `nil` means the property's default.

`persistent_table` keys differ: the config declared their defaults, so they read the default until
the file's first push.

## 0360. `clock.monotonic` is the system `CLOCK_MONOTONIC`, read live by `mantle.clock:monotonic()` (amends ADR-0202)

Amended by ADR-0361: the live read is `mantle.clock:now()`.

Decision 1 of ADR-0202 changes: `monotonic` is `CLOCK_MONOTONIC` seconds since boot, fractional,
not seconds since the capability started. A per-capability origin could not join a stamp from
another process (the wall ADR-0202's amendment hit for recording); now `mpris`
`position_updated_at` (microseconds) compares directly. `mantle.clock:monotonic()` reads the same
clock synchronously in the Renderer, before the first push, because the field is only as fresh as
`interval`. The push gating and suspend exclusion are unchanged.

## 0361. `computed` skips a capability's pre-push `nil`; `~/` paths; `clock:now()` (amends ADR-0359, ADR-0360)

1. `computed(deps, fn, before?)` holds `before` and skips `fn` while any capability dependency reads
   its pre-push `nil`, as `:map(fn, before?)` does; both build on `Signal::mapped`. A `fn` mixing a
   capability with other signals never runs if that capability never pushes. `:get()` and
   `on_change` still see `nil`.
2. A leading `~/` in a config-supplied filesystem path expands under `$HOME` once, in the Renderer:
   node properties in their parsers, capability actions through a hand list of path arguments.
   `mantle.storage`'s `contents` and `mantle.folders`' `watched` are keyed by the expanded path.
   Relative paths are refused as before; `process.run`'s `cmd` stays a `PATH` lookup.
3. ADR-0360's live read is `mantle.clock:now()`. The pushed field stays `monotonic`, so `.` and `:`
   no longer give two values under one name.
4. A `persistent_table` key its file lacks reads the declared default, so `set(key, nil)` reads it
   at once. The Supervisor still fills declared defaults into the file on `open` (ADR-0136).

## 0362. Touchpad scrolls coast after the fingers lift, with no opt-out

Wayland sends no kinetic events: a finger-source axis scroll ends with `axis_stop` and the client
decides what follows. Stopping dead reads as broken next to GTK and browsers, so a `scroll`
container coasts by default. The lift speed comes from drag's velocity sampler (the last 100 ms of
finger travel); below 100 px/s nothing coasts, above 8000 px/s is capped. The run is the existing
scroll tween, `out_cubic` over 0.75 s to `offset + v * 0.25 s`, clamped to the room, so it starts at
the lift speed and needs no `animate.scroll`. Wheel notches never coast. A new scroll event, a press
on the container, or a placed `:scroll_to`/`:scroll_by`/`:reveal` stops it.

Trade-off: no Lua knob until a config needs one; `stop_scroll` and the scroll methods already end a
run. A plain `scroll:set()` during the 0.75 s run is overwritten by it.

## 0363. A shader reads the desktop behind a panel by wlr-screencopy, unmixed from its own pixels

`effect.shader.input = "desktop"` gives a backdrop shader what other clients show behind the
surface, so refraction is config shader code instead of a per-compositor blur protocol. The frame
comes from wlr-screencopy `capture_output_region`, the region snapped outward to whole logical
pixels and resampled nearest. No protocol excludes our own surface (niri block-out and Hyprland
noscreenshare paint black), so the capture holds us too: each pixel is unmixed as
`(capture - ours) / (1 - α)` against a readback of what the surface presented. Where α ≥ 247 the
last desktop seen there is kept, and a change of 3/255 or less counts as settled, which breaks the
self-capture loop (a naive loop drew 600 paints per 10 s, since niri reports whole-region damage on
every output redraw). Capture runs at 30 fps while the desktop behind changes and 4 fps once
settled, so a change behind settled glass shows up to 250 ms late. Placement comes from the
layer-shell anchor and margins; `"active"` uses the entered output. With no capture possible the
input falls back to `"backdrop"`. Unused, it costs nothing.

The privacy line: a config can opt a node into reading other apps' pixels, only while that node is
drawn, and nothing is logged or persisted. Cost is opt-in eye candy: 0.05% renderer CPU and
+1.5 MB for static glass, 4.25% for a lens over a 60 fps animation.

Rejected: capturing while hidden (flicker), a GPU unmix pass, ext-image-copy-capture (no region).
Ceilings: other surfaces' exclusive zones and output transforms are ignored, the `glReadPixels`
readback is synchronous (upgrade: PBO), wlr only (upgrade: crop ext's full frame). Fractional scale
and the no-wlr fallback are untested live.

## 0364. A melted `shape` is traced on the CPU into the outline every consumer reads

`shape = { melt = k, parts = { {left, top, right, bottom, radius}, ... } }` joins 1 to 8 rounded
boxes with fillets of radius `k`: an n-ary round union (hg_sdf `fOpUnionRound`) of exact rounded-box
distance fields. A tab collapsing into a panel, tweened point by point as a `commands` contour, loses
fillet tangency mid-tween and spurs (a 178° turn measured); the melt keeps every frame tangent (under
~12°) because the field, not the points, is tweened. `animate.shape` tweens the parts and `k`; it
snaps between a contour and a melt, or between different part counts.

The field is traced by marching squares on a rectilinear grid, lines every 4 px plus one through the
middle of each part under 8 px on its thin axis, culled by a quadtree on the field's Lipschitz bound,
then projected onto the zero set by Newton steps and refined to 0.02 px chords. So any part from a
quarter pixel up shows and grows continuously, and the work is the perimeter at 4 px plus the thin
parts' own perimeter (1000x1000 beside a 0.5 px line: 0.8 ms; a 400x300 collapse: ~0.11 ms per
tween frame, release). The outline is the one `Shape` hands every consumer: fill, border band, inset
shadow, ring, input region and hit test. Loops carry hole flags from winding, so a void stays empty
and clicks miss it. A still melt traces once per unscaled size, shared by every scaled copy.

Rejected: tweening fillets as contour commands (spurs, above); melting sibling nodes (the shape is
one node's outline; siblings would need a cross-node field and layout); a GPU field per pixel (every
other consumer needs geometry, not pixels); kurbo `simplify_bezpath`/`fit_to_bezpath` (the tangent
threshold merges nothing on a polyline, and the outline is implicit). Ceilings (`ponytail:`): the
field is clipped 1024 px outside the box; `mantle_sdf` measures the biggest outline only, thinned to
256 points; rounded boxes are the only parts; the outline is G1 polyline, not exact arcs.

## 0365. Desktop input presents the least opaque pixel, capped at 88%, with unknown holes and a hysteretic unmix (amends ADR-0363)

A shader written the backdrop way, returning `mantle_input` outside its shape, painted an opaque copy
of the desktop over the whole read area; the surface cannot see behind an opaque pixel, so the copy
froze into a stale rectangle, and desktop shaders had to return `vec4(0.0)` where they did not bend.
Now one pass in the blend program (`LEAST_OPAQUE`) turns the output X over the unmixed desktop D into
the least opaque P that shows the same colour C = X + (1 − X.a)·D: per channel P.a ≥ (C − D)/(1 − D)
above D and (D − C)/D below it, the max wins, and within 1.5/255 of D (8-bit rounding plus slack) P.a
is 0, so the pixel stays live. Shaders now follow the backdrop contract in both modes.

P.a is capped at 0.88, rgb scaled with it: the next unmix divides by 1 − α, multiplying rounding by
8 at 0.88 and 25 at 0.96, which turned pleamar's glass black. The cost is a 12% ghost of the live
desktop through any strongly differing pixel. Where the surface covers a pixel at 235/255 or more,
the unmix reads noise, so the desktop there is unknown (alpha 0, premultiplied) instead of a value
kept forever; the pass presents it as X·0.88, independent of D, so it cannot flip known and unknown,
and a blurred read divides by its alpha to fill holes. The unmix keeps a pixel unless a channel moves
more than 3 + 3·(1/(1 − α) − 1) levels: compositor-versus-readback differences of a few levels,
amplified, otherwise re-triggered a capture every frame (586,363 changed pixels in 24 s over a still
background; now one capture, and 3 to 8 renderer ticks per 10 s). Trade-off: under glass near the
cap, a change behind smaller than about 25 levels waits for a larger one.

Background: pleamar presents its glass at a constant 0.88 and blurs premultiplied with unknown holes;
we took the cap and the holes, and kept the least-opaque conversion so unbent pixels stay fully live.

## 0366. `settled(name)` is a signal the engine writes on a node's own motion edge

A desktop mascot and a collapsing panel both swapped content on a `timer` matched to a tween's
length, and the two drifted. `animate` (ADR-0145) rejects per-frame Lua and the engine never calls
the shell on a tween's end; hover (ADR-0062) already solves this shape with a signal the engine
writes.

1. A node property `settled`, bound to a read-only `settled(name)` signal, written like `elided`.
2. `true` at rest and initially; `false` from the pass that starts a tween on the node until the
   tick that ends the last. The node's own `animate` tweens, its `move` and its scroll runs (wheel
   and fling) count; descendants do not, which keeps the walk and the meaning local. Scroll runs
   start and end outside a pass, so the client publishes their edge.
3. A keyframe run is one motion: holds, a `delay` lead-in and every loop of an infinite run keep it
   `false`. A counted run is `true` on its last frame.
4. A hidden or leaving subtree is skipped and reads `true`, matching `animating`; a removed node's
   name reads `true`.
5. Written only on the edge, so readers get one follow-up pass before the frame is drawn. `elided`
   and `settled` share one registry and one scene walk (`marks`), skipped until the shell's current
   evaluation has called either.

Trade-off: a node whose animated target reads its own `settled` bounces once per tween end. Not
built: a per-property or descendant-inclusive signal (a shell composes them with `computed`), an
`on_settled` callback (a callback has no memory, ADR-0062).

## 0367. A keyframes entry may start on `"current"` and carries a `run` number

ADR-0152 made a keyframe run depend only on its entry's presence and ADR-0153 added `pulse` to add
and remove it: that cannot replay inside the window, snaps the property when it closes, and always
opens on the fixed first frame, so a pupil mid-glance jumps. The mascot removed and re-added the
entry 1 ms apart to replay.

1. `run = <number>` is part of the run's identity: a different value starts the same frames again,
   mid-run or not, without a snap. Numbers only, since a boolean would also restart on its falling
   edge; non-finite numbers are refused, and so is `run` without `keyframes`.
2. `"current"` is a bare first frame, not `from` (which means nothing on screen yet and stays
   refused with `keyframes`). It is read once when the run starts: the running tween's last sample,
   else the retained value, else the resolved value, so each loop returns to the captured value. A
   property with none of these does not start the run, as the eased path does with no `from`.
3. Internally the frame holds the second frame's value until replaced; it is never ticked or
   painted. An `Option` frame would thread through every frame reader for no visible difference.

`pulse` stays the gate for entries that should leave. Not built: a live frame other than the first,
a restart that resets `delay` apart from `run`.

## 0368. Desktop input presents its own output held to 88%, gated by a sample compare, a request stamp and a hysteresis (amends ADR-0365)

Presenting the least opaque pixel made the presented alpha depend per pixel on the unmixed desktop
D, so where the frost was close to D the sharp live desktop showed through and D's noise (±8 levels
at the cap) reached the screen as speckle and doubled text. The surface now presents the output
itself held to 0.88, and nothing where it shows the desktop (within 1.5/255); D's error no longer
reaches the screen directly. Gates, in order:

1. A capture whose sampled bytes (one in 13) match the last one's within 3 is not unmixed and
   repaints nothing: pleamar's loop breaker. A change narrower than the step can go unseen.
2. A pixel is unmixed only once its presented value has outlasted one capture request, since a
   capture may still show the paint before its request and the unmix error is multiplied by
   1/(1 − α). A capture that only skipped such pixels keeps the live rate.
3. D holds unless it moves more than 3 + 2·(1/(1 − α) − 1) levels: 3 over clear paint, about 17
   at the cap.

Pixels covered at 92% or more stay unknown and are staged as the nearest known pixel in their row.

Measured, release: without the hysteresis, the stamp alone cycled every 0.5 s (rounding amplified
past 3 levels, about 7,800 pixels repainting), 5 to 7 ticks per 10 s idle; with it, 1 to 2. Choosing
between the last two paints by distance to the previous D sustained a limit cycle at 18 to 19.
Raising the unknown cutoff to 97% unmixed a rim lit to 93% at 14x noise and speckled it worse than
the row fill. Paint drawn over the glass adds to its 88%, so a config keeps the total under 92%.

Limit: a shader that changes a pixel before every capture request never unmixes it, and the desktop
under it freezes; the upgrade is a copy of the presented pixels per request. Memory is about 20
bytes per read pixel plus the texture.

Amended by #115: unknown pixels are staged as the nearest known pixel by Manhattan distance (two
raster passes), not the nearest in their row; the row fill streaked under wide opaque paint and left
fully covered rows unknown. Headless rustc harness with release flags, 3440x1440 with 30% unknown in
wide blocks: 23.7 to 13.2 ms median.

## 0369. Signal CPU budget: hard limit only for runaways; the frame target warns (amends ADR-0281)

ADR-0281 decision 2 set one 2.5 ms thread-CPU cap per outermost evaluation and made an overrun an
error. That is a frame-time target enforced as a failure, and CPU time scales with the machine:
anasgets111/dotfiles#7 had a launcher chain of 0.20 to 0.28 ms on the dev machine that exceeded
2.5 ms on a 4-core laptop. Tiles vanished and key and click handlers raised. The error also named
the wrong signal: nested resolution shares the outermost deadline, so it was raised in whichever
computed was running at expiry, such as a trivial `util.today`, not the one that spent the time.

Decision:

1. **Runaway cap.** `RUNAWAY_CAP` is 50 ms of thread CPU per outermost evaluation, 20x the old
   cap, and overrunning it is still an error (`exceeded the 50ms CPU limit for one evaluation; a
   runaway loop?`). Every mechanism stays: lazy wall and CPU deadline, the hook every 1000
   instructions, the Rust-boundary gate, the nesting cap, the pass cap and the GC pause. The failed
   evaluation memo is unchanged: it keeps any error from a computed whose budget started fresh,
   Lua errors included, not only runaways.
2. **Frame target.** `FRAME_TARGET` is 2.5 ms and only warns. When an outermost evaluation ends
   with its CPU clock anchored, it measures the CPU it spent; over the target and under the
   runaway cap (a runaway already raised its error), it logs one warning. The blame is sampled: each
   instruction-hook tick charges the innermost level's site (a computed's creation site, or none for
   a handler, timer, action or held read), and the site with most ticks is named, or "outside any
   signal" when none has most. No clock is read per computed. A first design timed each computed
   with `Instant` and cost about 140 ns per evaluation (a 16-link chain went from 715 to 852 ns).
3. **Dedupe.** Once per slowest site, cleared by `signal::begin_evaluation`, since a reload reuses
   the VM. Every site-less overrun shares one key, so only the first slow handler per reload warns.

Limits of the sampling: resolution is one tick per 1000 VM instructions, so an evaluation under
that blames nothing, and time inside a native call (`fuzzy`, `json.decode`, `string.rep`) has no
instructions and is never attributed; with no ticks the warning says so. Instructions, not time,
weigh the sites, so a few expensive calls can lose to many cheap instructions. Wall descheduling
no longer misblames, since the clock is CPU.

Trade-off: a slow getter now costs frames instead of failing. A runaway stalls the thread up to
50 ms before it stops, 20x longer than before, and the damage compounds:

- A pass with N distinct runaway computeds costs min(N x 50 ms, 2 s) instead of N x 2.5 ms; the
  2 s pass cap is reached at 40 runaways, not 800.
- A runaway that reads an animated signal costs about 50 ms per frame.
- A runaway key or click handler adds 50 ms of latency per event, the lock screen included. That
  degrades input; it does not lock the user out.

Memoizing across separate `:get()` calls outside a pass and the 2 s pass cap are unchanged.

## 0370. Scratch targets round up to 64 px size classes, used from their top-left (amends ADR-0217, ADR-0254, ADR-0256)

Exact-size pooling missed every frame for a box tweening its size; on an i5-6300U/HD 520 `draw_backdrop`
was 17.5%, 12.5% of it femtovg's `GlTexture::new`. Each side now rounds up to a multiple of 64 (at most
63 px waste a side) and the pool keys by allocated size; its caps stand. The used part is the top-left in
canvas coordinates (`FLIP_Y` about the allocated height): femtovg paints scale their extent by allocated
over used, and the blur, blend and `effect.shader` passes clamp reads to the used span inset by half a
texel, which is `CLAMP_TO_EDGE`. femtovg cannot clamp, so anything it samples off texel centres (a
transformed offscreen, a fractional cast, a text raster, a skewed backdrop copy) is allocated exactly.
Headless 800x600, four tweening glass cards: textures made per 100 frames 2769 -> 0, RTX 3080 5.5-6.1 -> 0.71 ms.
Rejected: clearing or edge-copying the slack (transparent is not the clamped edge; a copy costs a flush and blit per composite).
ponytail: a snug target still misses per size under a moving transform; upgrade by copying the edge into the slack.

## 0371. Image files are watched with inotify on their directories, and polled only where that fails

A non-system image path (`FileVersion::is_static`) can change under an unchanged list (tray icons,
ADR-0031; an atomically saved wallpaper). A 500 ms stat memo owing a repaint at its window's end
looped, since a draw looks its file up twice: an idle `~/Pictures` wallpaper redrew twice a second
(20 paints per 10 s on an HD 520, 0 after).

Decision: one inotify fd in the main loop's poll set watches each remembered path's parent
(close-write, move, create, delete, attrib, move-self); `ImageCache::poll` re-stats only named paths
and cues only changed versions, shader samplers included. Watches are refcounted per descriptor and
released with a path's last cache slot; overflow re-watches everything. A symlink, a missing directory
or a refused watch (ENOSPC: `max_user_watches`) falls back to a 500 ms stat that retries the watch.
Rejected: a watch on the file itself, which follows the inode an atomic save replaces and cannot see
a missing file appear.

## 0372. A budgeted evaluation defers collection by lending the collector credit (amends ADR-0290)

The outermost `CpuBudget` lends the collector 1 GiB (`LUA_GCSTEP`, negative KiB) and returns it on
drop, stepping only if the debt is then positive, so a getter's allocation is paid after its budget
and the heap's pause credit survives. It replaces `gc_stop`, whose restart zeroes the debt (ADR-0290)
and made every allocating getter start a cycle. Idle clock push, real bar config: 1.0 to 0.08 ms.

ponytail: anything that ends a cycle inside a getter (`collectgarbage`, a mode switch, an emergency GC)
resets the debt, so the returned credit forces one extra cycle. Upgrade: refuse `collectgarbage` in getters.

Amendment, ADR-0443: the collector is stopped and run between frames; Lua 5.5 has no credit to lend.

## 0373. `femtovg_path` drops zero-length curves; no cross-frame path cache

femtovg halves a cubic until flat or 10 levels deep; one whose points coincide never tests flat: 2047
calls, nothing drawn. A `corner` whose pieces differ only below f32 emits them: the heavy-shell outline
card took 57,399 calls per fill and border, 97% of tessellation. A curve whose f32 points all equal the
pen is skipped, which femtovg's own point merge makes pixel-identical. Heavy-shell fx: 17,951 to 461 calls a frame.

Rejected: caching `Path`s across frames. 0.4 µs saved per rounded rect, 7 KiB a path, and femtovg keys the
full transform, so every scrolled box misses.

## 0374. A keyed `list` with `scroll` builds only its window (implements ADR-0191)

A 1000-row launcher resolved every row; a selection write ran 1000 `computed`s. `list_pass_cost`
p50, 1000 rows: selection 4.50→0.30 ms, `reveal` 1.12→0.08, query 1.77→0.74.

1. **No API.** `key` pairs, own `scroll` gives the axis. `each` runs for items within a viewport of
   either edge, planned from last pass's size; the window holds until half that margin is used.
2. **Margin, not spacers.** The first and last shown items carry the rest's estimated extent as
   solver margin (`LayoutStyle::window`); a spacer hit the 8192 px cap. Extent, clamp, `reveal` hold.
3. **Scrolled out is hidden, not removed:** no exit (ADR-0150), and a row built before returns
   without its entrance; named state survives. A wheel near the window's edge falls back to a pass;
   a short pass owes one more. The first layout builds all.

## 0375. A pass's computed answers carry into its follow-up pass

The evaluation memo stays per pass, but `pass_if_dirty` hands its answers to the next pass while a
layout or scroll follow-up is owed. An entry is reused only if its computed has not run since the
pass closed and no input, nested computeds included, was written since its run. A turn owing no
follow-up drops the carry, so no Lua value is held while idle. A node reading both a moved
`geometry` and a computed ran the body twice per write (pass plus follow-up); now once.
Rejected: keeping each computed's last value for good, checked on every read. It roots output
tables across turns (why `Output` keeps only a `Plain` copy) and freezes impure bodies indefinitely.
Cost: an impure body's answer holds through its pass's follow-up.

Amendment, ADR-0147's: the follow-up's carry now spans the passes of one turn.

## 0376. `:map` and `computed` take `on_change`

Amends ADR-0288 decision 1. A `persistent_table` key is a `:map` over `mantle.storage`, so a
config hooked the whole capability and diffed keys by hand, or hooked every source of a computed.

1. `s:on_change(fn(current, previous))` on `:map` and `computed`, and so on store keys. `delay`,
   `pulse` and per-node signals still have none (the method reads `nil`).
2. Map bodies stay pure: the handler runs in ADR-0288's drain, in the same rounds under the same
   8-round cap and per-handler budget, never inside the map.
3. Registration reads a baseline and fires nothing; a raising read leaves no baseline, and the
   first good read is adopted silently. A drain re-reads a watcher only when
   `written_since(stamp, [its cell])` holds, which follows the computed's current inputs, and fires
   when `same_value` differs. A watcher is held strongly until `clear()`; a weak one stopped firing
   once its computed was collected. A change left at the cap becomes the baseline.

Rejected: re-reading every watcher each turn. The memo lasts one pass, so that runs every watched
map once per turn with no source written.

## 0377. Android connection capability backed by a D-Bus daemon

`mantle.android_connect` follows COSMIC's headless Rust `kdeconnect-service`
(`io.github.hepp3n.kdeconnect`) over the session bus and supports no other backend. The TLS
socket, packet framing and UDP discovery on port 1716 stay in that daemon. Nothing D-Bus-activates
it: the capability is unavailable until the name has an owner. The daemon takes its name before it
serves its object, so setup retries with backoff, and `available` turns true once `ListDevices` and
`MountedDevices` answer. This lifts the roadmap's "Won't do" row for KDE Connect.

Rejected: parsing the protocol in the supervisor (`kdeconnect-proto`), which would put untrusted
LAN packets in the shell process. Rejected: KDE's `kdeconnectd` (`org.kde.kdeconnect`), whose Arch
package depends on Qt 6 and 18 KDE Frameworks libraries.

## 0378. `mantle.network` keeps per-interface Wi-Fi facts only in `wifi_devices`

The flat `scanning`, `strength`, `wifi_ip` and `available_networks` copied `wifi_devices[1]`, so
every push carried the access-point list twice: 4142 → 2187 JSON bytes with 20 access points.

1. Configs read the primary interface as `wifi_devices[1]`, `nil` without Wi-Fi hardware.
2. The flat join fields stay: a `connect` with no Wi-Fi device reports its error there, with no
   device entry to hold it.
3. The flat `ssid` stays: only it says the default route is wired (`"Ethernet"`).

Rejected: field-level invalidation of capability pushes. `:map` and `computed` already drop
unchanged outputs, so a strength tick re-resolved the same 5 of 18 fixture nodes either way and
saved 4 map calls; per-field tracking needed a proxy `:get()` table that breaks `rawget`/`next`.

## 0379. The renderer runs on one malloc arena too

Extends ADR-0354 to the renderer; `mallopt` does not survive `exec`, so the Supervisor's cap never
reached it. Up to four decode workers, the shaping thread and the socket thread each kept an arena
of freed chunks. `tools/heavy-shell`, 3 runs each, 30 s after busy: Private_Dirty 62.9 -> 60.0 MB
(every capped run below every uncapped one; spread 1.8 MB), Rss 100.8 -> 97.9 MB. `M_ARENA_MAX=2`
measured the same.

Cost: those threads share one malloc lock for allocations under the 1 MiB mmap threshold
(ADR-0123). Busy main-thread CPU (42.5% vs 43.0%) and repaint time per surface (p50 2.56 vs 2.55
ms over 10 s windows) did not move; stalls shorter than a window would not show.

## 0380. A paint cancels the decodes no surface still draws, and the queue serves the newest first

Amends ADR-0185, where eviction was the only cancel: scrolled-off, hidden or replaced `async`
tiles kept decoding, and at the 64-job cap the oldest, scrolled-away requests held every slot and
ran before the tiles on screen.

1. **Cancel.** `ImageCache::trim` already receives the requests every mapped surface's last list
   names. Each Pending entry outside that set is evicted through the existing path (`unwant`,
   reported in `cancelled`, ADR-0185), unless it was asked since `paint_start`: its surface has
   not recorded its list yet. `unwant` also drops the key's queued job, so a cancel frees its slot.
2. **Order.** The job queue is a `Mutex<VecDeque>` + `Condvar` with the same bound, popped newest
   first: what was asked last is what is on screen. Only `async` images queue, so there is no
   background class to keep FIFO.

Rejected: a priority queue or per-surface queues; cancellation already removes the stale work. Not
measured on hardware: `tools/heavy-shell` has no fixture that scrolls through many large images.

## 0381. PAM: one live conversation per lock or challenge, every prompt and line relayed

Amends ADR-0241, which assumed no module asks more than once: pam_systemd_home re-prompts after a
wrong password, pam_google_authenticator asks for a password then a code, and pam_fprintd shows an
info line before any prompt. Every prompt and line now reaches Lua through one secure field,
unmasked for an echo-on prompt, so typed text never crosses Lua or the action log.

The lock worker starts on `Locked`, so PAM's prompt is on screen before anything is typed; an early
answer is held for the first masked prompt. A lock worker that showed any line before its first
prompt (faillock's preauth refusal is info) is restarted by the next submit. Polkit's
helper starts on the first submit instead: closing it fails its `fgets`, and faillock counts every
cancel. An expired password unlocks, as in GDM: the session is already logged in.

The 30 s reply timeout runs only between an answer and PAM's next frame, since pam_fprintd waits
after an info line. The cost: a module wedged before the first prompt hangs with no error.

Rejected: a `respond(text)` action for echo-on prompts, which puts the text in Lua and the
action log; starting polkit's helper with the challenge.

Amendment (#7): `identities` are polkit's `unix-user` entries as offered, since polkitd expands
groups; the default is the session's uid when offered, else the first (GNOME, KDE). Switching ends
a running helper, which costs an attempt only once it was answered.

## 0382. Lock fingerprint: a second PAM stack beside the password, first success wins

The lock runs a second worker on its own `mantle-fingerprint` service, only when that file exists,
with no fallback. Either worker's first `Success` unlocks and stops the other; a fingerprint
failure never touches `attempts` or `error`. The stack is `-auth requisite pam_fprintd.so
max-tries=-1 timeout=-1` between faillock `preauth` and `authsucc`, with no `authfail`: pam_fprintd
retries misses itself, so any other end (no reader, device claimed, lockout) turns fingerprint off
until a password submit or the next lock. `requisite`, because `authsucc` after a failed scan
resets a below-threshold tally. Packages ship it.

Rejected: one stack with pam_fprintd first, which blocks typing until the scan times out; KDE's
250 ms timing heuristic; restarting on failure with a brake, which duplicates pam_fprintd's retries.

Amendment: pam_fprintd retries misses, never a failed claim, and a suspend makes claims fail. fprintd
1.94.5 cannot close a reader it has suspended (fprintd#225), so the worker is stopped (SIGSTOP) at
`PrepareForSleep` and killed on resume, when the reader can close. A lock's scan started within a
minute of a resume is started again 3 times when it ends, the last past fprintd's 30 s idle exit.
Drop the freeze once fprintd!259 is in the versions distros ship; keep the retries, which also cover
a reader slow to come back. Rejected: releasing the reader before sleep, since fprintd acts on the
same signal and suspends it first.

## 0383. Virtual audio devices: null sinks on the mixer's connection, modules in one `pipewire -c` child

`set_virtual_devices` declares null sinks, combined sinks, loopbacks, echo-cancel sources and
filter chains. A module runs in the process that loads it, and no protocol call loads one into the
daemon, so every module kind goes into one generated client conf that a Supervisor-owned
`pipewire -c` child runs, `PR_SET_PDEATHSIG` tying it to the session; it respawns with the mixer's
backoff, a changed list restarts it, so those devices drop briefly (unmeasured), and so does the
mixer reconnecting after PipeWire restarts, since the child outlives its daemon with no modules. A null sink is
the `adapter` daemon factory, which a client conf cannot export, so the mixer creates it on its own
connection with `object.linger = false` and recreates it on reconnect. The declaration belongs to
the generation that sent it: a reload keeps it until the next call, a replaced Renderer's goes.

Rejected: `pw_context_load_module` in the Supervisor (unsafe FFI, DSP and crashes shared with it,
idle memory); pipewire-pulse `load-module` (no filter chain, lost when pipewire-pulse restarts);
`pipewire.conf.d` drop-ins (files left behind, a PipeWire restart to apply).

Amended by #108: the child waits for the mixer's first snapshot, since one started before PipeWire
runs with no modules; each later connection restarts it once. Every hydration path signals through
`MixerState::hydrate`. Rejected: restarting on every connection, which started a child declared
before the first snapshot twice.

## 0384. SVG `<image>` draws `data:` URLs only, under limits per document

usvg's default href resolver reads any path whole: a FIFO blocks the dispatch thread forever and
`/dev/zero` exhausts memory, from an SVG any D-Bus client can hand over as a tray icon. Strings now
resolve to nothing, as browsers do for an SVG used as an image and usvg does below the top level.
Only absolute links break (`resources_dir` was never set); every `<image>` in the installed themes
is a `data:` URL. Each document gets one byte budget for nested SVG, one pixel allowance for
rasters typed by their header, nesting 1, element depth 256, 256 clip/mask/marker and 16 patterns:
usvg recurses per `<tspan>` and per link with no limit, and 256 pattern links overflowed 2 MiB.

Rejected: reading absolute hrefs through `read_capped`, which closes the freeze but still lets any
client's icon draw any image the user can read.

## 0385. Lock before sleep: a logind delay inhibitor, released by the next lock report or after 3 s

`docs/surfaces/lock.md` promised a lock before suspend that nothing implemented, so a lid close
resumed unlocked. The Supervisor now holds `Inhibit("sleep", "delay")` once a Renderer reports
`CanLock(true)` (a `lock` whose tree can authenticate), skips sleeps while the current one reports
`false`, and on `PrepareForSleep(true)` takes the same lock path
as `loginctl lock-session`, closing the fd on the Renderer's next `LockReport` (`Locked`, or a
refusal that leaves nothing to wait for), at once if already locked, or after 3 s. logind's own cap,
`InhibitDelayMaxSec`, defaults to 5 s; at 3 s the shell gives up first and logs that the lock was
late, and a raised `InhibitDelayMaxSec` cannot stall a suspend on a dead Renderer. Lock latency on
hardware is not yet measured. Resume takes a fresh fd; a refused first one is logged once and not
retried. Rejected: a Lua opt-in, which leaves every config unlocked by default.
Amended by #122: a replacement for a Renderer that reported `CanLock(true)` starts unknown, and a
sleep waits, within the same 3 s, for its first `CanLock`. Every generation sends one, `false` when
its startup evaluation or apply fails, and an owed relock answers the wait without a second lock
frame. Rejected: keeping the last `true`, since a lock sent before the replacement connects is
dropped and a config that dropped its lock would be asked for one.
Amended 2026-11-28: a sleep stops both lock PAM conversations before logind hears the lock is
ready, and none starts until `PrepareForSleep(false)`, even for a lock taken during the sleep;
resume starts them for a held lock. A scan or password answer landing after the delay was released
could otherwise unlock a sleeping machine, for example a fingerprint reader in the power button
that reads the press which suspends. Stopping SIGTERMs the worker while its stdin is open, so the
module dies instead of failing and `pam_faillock` counts nothing; the fingerprint stack has no
`authfail`. Rejected: letting PAM run until resume.

Amendment: a refused delay is asked for again after 1 s, doubling to 30 s, and on each resume. One refusal, such as
polkit restarting, had left every later suspend not waiting for the lock.

## 0386. SVG draw cost is counted from the parsed tree and refused past 2^28 weighted pixel writes

resvg cannot be interrupted and draws a shared mask or pattern once per shape using it; usvg decodes
an `<image>` href once per conversion (`<use>` copy, marker vertex, `objectBoundingBox` mask or clip,
filtered shape). So the image may sit in none of those nor in anything an `href` names, and before
drawing, `draw_cost` walks the tree as `resvg::render` does, charging each layer, clip, mask, pattern
tile and filter pass per use. Weights put every kind at 2-3 ns in release: 2^28 is under 0.9 s, an
8192 px PNG decoded inline takes 0.45 s, and the costliest of 36,352 installed SVGs at 256 px
(breeze `kiten`, blurs) needs 82M, 3.3x headroom; at 512 px two icons are refused. Render stays
inline (ADR-0122); its worst case is now bounded. Rejected: a wall-clock timeout, which cannot stop
resvg or free a decode worker it holds, and a separate process, a new trust boundary for one call.
Superseded by ADR-0387 (2026-11-12): `draw_cost` is removed and `image` SVGs rasterize on the decode
workers; the refusal of an `<image>` usvg would decode per use is kept.

## 0387. SVG draw cost is not estimated; app-supplied SVG rasterizes on the decode workers

ADR-0386's `draw_cost` is removed. It leaked: a clip child with its own `clip-path`, `feMerge` with
500k inputs, `feOffset` result lookups (quadratic), paths charged by area rather than segments, and
nested SVG layer caps all drew far past their charge. It also refused real icons: breeze `kiten` and
`parley` at 512 px, a 256 px icon on a 2x display (`kiten` needs 82M at 256 px, so about 330M of the
2^28 ceiling at 512). KDE, GNOME, Quickshell, DankMaterialShell, Noctalia and Waybar estimate nothing.
Kept: the structural caps of ADR-0384 and the refusal of an `<image>` usvg would decode per use.
Replaced by rasterizing an `image` node's SVG on the decode workers whatever `async` says; themed
icons stay inline for a complete first frame (ADR-0122). Deferred: a killable helper process.
Correction: every `icon` stays inline, an absolute path included, and so do file masks and shader
samplers.
Amendment, ADR-0430: shader samplers decode on the workers.

## 0388. SVG filters are limited to QtSvg's primitives

usvg and resvg overflow or unwrap on some filter values, which aborts the release Renderer: an
`feConvolveMatrix` order, an `feTurbulence` seed or frequency, an `feMorphology` radius in
bounding-box units. The pre-parse walk now refuses any `fe*` element outside `feGaussianBlur`,
`feOffset`, `feFlood`, `feMerge`, `feComposite`, `feColorMatrix` and `feBlend` (QtSvg's set). Of
87,217 SVG files under `/usr/share` (by path), files using each: `feGaussianBlur` 322,
`feColorMatrix` 76, `feComposite` 7, `feFlood` 4, `feOffset` 4, `feBlend` 4, every other primitive
0, so none is refused. Rejected: bounds per attribute (82f4502d), which tracked one panic at a time
and still missed values scaled by a bounding box or transform. A huge offset or filter region still
panics in tiny-skia; a killable helper process was planned to cover that (declined in ADR-0389).
Correction: a huge `feGaussianBlur` `stdDeviation` also overflows resvg's box blur, and CSS
`filter: blur()` or `drop-shadow()` reaches it with no `fe*` element; the helper covers those too.
Correction (2026-11-12): `SVG_FILTERS` (`renderer/src/image/svg.rs`) allows eight filter elements,
including `feMergeNode` alongside `feMerge`.

## 0389. SVG rasterizes in-process: the killable helper was designed and declined

ADR-0387 and ADR-0388 deferred a killable helper process for the SVG cases the caps cannot reach.
Design: one long-lived helper per decode worker, about 300 lines, 3 s and 10 s kill deadlines.
Measured: a typical icon rasterizes in 0.05 ms in-process and 0.09 ms through a helper; a helper
starts in about 1.7 ms; the slowest installed icon at 512 px takes 0.68 s. The maintainer chose to
accept the remaining risk rather than add a process boundary. Kept: the structural caps (ADR-0384)
and the filter allowlist (ADR-0387, ADR-0388). Open: a hostile SVG can still abort the Renderer
through a few filter values, and can still freeze it when drawn as an `icon` on the dispatch thread.
Rejected: the helper process, which stays the upgrade path if that risk stops being acceptable.
Correction (2026-11-12): the filter allowlist is ADR-0388 alone, not ADR-0387.

## 0390. A compositor missing a required global stops the Supervisor instead of a respawn loop

Amends ADR-0058. A compositor without `wl_compositor`, `wl_shm` or `zwlr_layer_shell_v1` made the
Renderer's bind fail with exit 1. The Supervisor read that as a crash: three respawns, a 30 s wait,
again, for the whole session. Those binds now exit with `EXIT_COMPOSITOR_UNSUPPORTED` (69, sysexits'
`EX_UNAVAILABLE`; the Renderer already uses 1, 2, 70, 71 and 101 for a panic) after an `error!`
naming the global. `unrespawnable` treats 69 like `EXIT_COMPOSITOR_GONE` (71): the Supervisor logs
the reason and stops before the restart brake. Optional globals (xdg-shell, session lock, blur, data
device) still degrade. A Renderer from an older build exits 1 and is still respawned. Rejected:
running panel-less without layer-shell, and leaving the brake to slow a loop it never ends.
ponytail: the Supervisor exits 0 after either code.

## 0391. The session-locked marker is per compositor

Amends ADR-0060 and ADR-0222 decision 2. One `$XDG_RUNTIME_DIR/mantle/session-locked` per login let
a shell in a nested compositor set or clear the outer shell's marker, so a restarted outer
Supervisor skipped a relock or asked for a password it did not need. The marker is now
`session-locked-<display>`, keyed by `$WAYLAND_DISPLAY`. `/` becomes `%_` and `%` becomes `%%`;
other bytes stay raw. Every `%` starts an escape, so distinct displays never share a name, and the
name is one file in the runtime directory. A connectable display is under 108 bytes (std's
`UnixStream::connect` refuses `sun_path` length), so the name is at most 229 bytes. An absolute
display directly inside `$XDG_RUNTIME_DIR` keys by its file name, as libwayland resolves relative
names there. An unset or empty display keeps the bare name. logind's `LockedHint` stays per login.
Rejected: `%XX` escapes (can pass NAME_MAX), keying by the instance directory (holds the pid, so it
does not survive the restart the marker exists for), and reading the old bare marker after upgrade
(brings the sharing back; costs at most one missed relock before logout).
ponytail: a Renderer handed an inherited `WAYLAND_SOCKET` ignores the display, so the key and the
length bound do not hold for it; that fd is single-use, so such a shell cannot respawn anyway.

## 0392. Engine-written signal names are kept only while something reaches them

`hover`, `hover_rect`, `focused`, `focus_visible`, `pointer`, `scroll` and `geometry` names, and
`elided`/`settled` marks, kept a registry entry for the Renderer's life, so names built from
changing ids (`hover("tray_" .. id)`) grew all session. After each successful layout pass, an entry
goes when nothing reaches it: no handle on its cell beyond the registry's own (`Signal::held`), and
no reader edge, meaning no live computed and no surface's last resolve read the cell
(`tracking::has_readers`). Reader edges count because a computed that asks for a name inside its
body holds no handle between runs; dropping the name left it reading a cell nothing writes. Reload
persistence (ADR-0062, ADR-0069) holds because a reload's evaluated output keeps the new tree's
signals until the pass that applies it. Trees hold signals as Lua userdata, so a removed node's name
goes at the first pass after Lua collects it; a node removed rather than hidden may lose its offset
and `hover_rect` then, and `reset_on_close` stays the reliable reset. Rejected: a GC per pass
(unmeasured cost on every pass) and sweeping by what trees bind (ignores Lua-held handles).
ponytail: `has_selection` is exempt, because no node binds it and `write_selection` writes by name,
so its names still grow with each distinct `focus_target`. Upgrade: sweep it against the text
fields' focus targets.
Amended by #103: a `has_selection` name now stays while it is held or a retained text field
declares it as `focus_target`, and goes otherwise. Its sweep runs only on a pass that finds more
such names than the last sweep kept, so a by-name reader costs nothing on steady passes (8.04 ms
against 8.06 ms on main, 2,000 fields, debug); targets come from that pass, never a cache.
ponytail: a reader asking every pass for a name no field declares pays the tree walk each pass
(+1.3 ms there); upgrade: collect targets during a walk the pass already makes.

## 0393. An offscreen layer past the GPU's texture limit paints unfiltered

`TextPainter` reads `GL_MAX_TEXTURE_SIZE` once from the surface's glow context, and `scratch`
refuses a target with a side past it (after the 64 px rounding). femtovg 0.27 checks neither: its
framebuffer comes out incomplete, `set_target` binds nothing, and the parent stays bound, so the
layer's draws landed in the parent with no clip, mask or effect. A refused layer now
takes the `None` path an allocation failure already takes: a clip, `mask` or `effect` paints its
subtree unfiltered inside the parent's scissor, a single pass (blur, blend, shader, inset shadow)
is dropped, and a node mask draws nothing (ADR-0297). A gradient or image mask past the limit
leaves its subtree unmasked, as ADR-0255 decision 7 allows. The development GPU's limit is
32768 px; the test lowers it to 32. Rejected: rendering the layer downscaled to fit, which threads
a scale through every pass for a case only a huge subtree on a HiDPI output reaches.

## 0394. A Renderer speaking another wire protocol stops the Supervisor with exit 76

Amends ADR-0058 and ADR-0390. After a package upgrade, the running Supervisor could respawn the new
Renderer, whose frames it could not decode: a hangup, exit 70, a respawn into the same failure.
`ConnectionHandshake` now carries `PROTOCOL_VERSION`, a `u32` bumped by hand when a frame's encoding
changes; a Renderer older than the field sends none and reads as 0. After the pid claim, a mismatch
is logged with both numbers, recorded, and the connection closed. The Renderer exits on the EOF; one
that ignores it is killed after `WEDGED_KILL_AFTER` (5 s), the wedged-peer path. Its departure stops
the Supervisor with `EXIT_PROTOCOL_MISMATCH` (76, sysexits' `EX_PROTOCOL`), nonzero unlike
ADR-0390's 0 because starting `mantle` again runs the installed pair and fixes it. Control clients
are not checked. Rejected: stopping on any crate-version change, which turns every compatible
upgrade's next crash into a full stop. Deferred: the Supervisor re-executing its upgraded binary
(#104). ponytail: a missed bump goes unnoticed; upgrade path is a golden of each frame type's wire
shape.

Amended by #105: the delayed kill is sent to the main loop instead of signalled from the timer task.
It kills the group only while the generation is the authoritative `Child` and unreaped, because only
that loop reaps it and an unreaped pid cannot be reused. Rejected: `pidfd_send_signal`, which
reaches a whole group only from Linux 6.9.
Amended by the wire guard: the frame types derive `JsonSchema` under `shared`'s `schema` feature,
and a test hashes their schemas (keys sorted, descriptions dropped, FNV-1a) against a recorded
`(PROTOCOL_VERSION, hash)` pair, so a shape change without a bump fails `just test`. It is a
constant, not a `check_generated` golden, because `UPDATE_STUBS` would rewrite a golden and pass a
missed bump. A compatible `#[serde(default)]` field needs a bump too. This retires the ponytail
above.

## 0395. Uncovered codepoints are looked up after the reply

With a waker (the Wayland loop), the shaping worker answers a shape request from the faces already
loaded and queues each codepoint they lack, once, for a probe thread that runs `fc-match` (queue
capped at 1024). Only a change to the font database bumps the font generation: a new face file, a
changed generic mapping, or a replaced chain. A bump reshapes results holding a missing glyph, drops
every solver tree (unchanged nodes keep their memo and taffy cache under ADR-0294 and are never
compared again), recounts multiline field drafts, runs a whole-scene pass from the main loop's own
count (a narrowed pass records the scene's generation for instances it never laid out), forces a
whole repaint through `PaintKey`, and drops kept rasters. Measured: one shape call with 100
uncovered codepoints went from 1.49 s to 0.27 ms. Cost: the first frame draws boxes until each
lookup lands, about 15 ms apiece (#110), and each bump costs a solver rebuild, a pass and a repaint.
Without a waker (`mantle check`, screenshots) shaping still waits. Rejected: a budget of about 8
lookups per request (still stalls and reflows); a generation inside `Measure::Text` (unchanged
nodes never compare it). ponytail: windowed-list sizes off the window and an unfocused field's
scroll offset keep box widths until relaid (#111).
Amended by #110: until the first frame is drawn, lookups run before the reply under one 100 ms
deadline shared by all of startup (about 6 `fc-match` calls), spent once per process, so the first
frame draws fallback text in its face. Past the deadline, or after the first frame, they go to the
probe thread as above. Measured: 5 fallback files cost 40 ms once; 100 uncoverable codepoints stop at
109 ms.
Amended by #111: a landing also scrolls each multiline field back to the byte its top row started
at, from an anchor the app passes with each scroll it sets; an anchor taken at another wrap width is
dropped and the px offset kept. Windowed-list sizes off the window move to #125.
Amended by #125: the landing fan-out, the app-passed anchor and both ponytails are replaced by
ADR-0399.

## 0396. An undecodable Supervisor frame is skipped only when its kind's loss is safe

Any decode failure in the Renderer's pump ended the connection, and the respawned Renderer was sent
the same frame, so one unreadable frame restarted the shell in a loop. A frame that fails to decode
is now skipped when its `kind` tag reads as a string on `SKIPPABLE`, ten kinds listed by hand; the
first skip per kind is a `warn!`, later ones `debug!`. Everything else still ends the connection:
`SetSessionLock` and `IdleEvent` (either can lock the screen), unknown kinds, unparseable JSON, a
missing or non-string `kind`, and length or I/O errors. A skipped `Call` or `SetState` leaves its
control client to time out (5 s). Rejected: skipping any decode failure (fails open on lock frames)
and a deny-list (a new kind would default to skippable). Still open: a malformed first
`SetSessionLock` loops with the session unlocked (#123).
Amended by #123: a `SetSessionLock` that fails the typed decode no longer always ends the
connection. If its `data.locked` reads as a bool, that value is forwarded. If not, and the last lock
frame the pump forwarded did not ask for a lock, it is forwarded as a lock and the connection stays
open, since ending it respawned into the same frame with the first lock never taken. Once a lock was
asked for, the connection ends as before: lock and unlock share one body, so a lock forced over a
held one answered a correct password with nothing while the Supervisor refused every retry; ending
it clears `unlocking` through `RendererLost` and the relock brings a fresh prompt. Every lock the
Renderer takes comes through its pump, so the pump's flag tracks the last lock asked for. Under a
total skew each correct password costs a respawn and the session stays locked until a VT switch: it
fails closed where base failed open. Rejected: reading every unreadable frame as a lock (locks the
user out after a correct password); capping respawns (ends the loop with the session open, since the
Supervisor is not a Wayland client). Still open: a frame whose `kind` cannot be read.

## 0397. A reload's surfaces are drawn first, then swapped back to back

`eglSwapBuffers` commits, and a reload painted and swapped each changed surface in turn, so one
reload's commits landed spread over the turn and full-screen panels could show old and new looks in
different frames (#116). On the reload turn every changed surface is drawn, then all are swapped in
one run; surfaces the reload removes are skipped and destroyed after the swaps, not before. Other
turns keep paint-and-swap per surface. Batched draws skip `EGL_KHR_partial_update`, since nothing
promises a damage region survives other surfaces becoming current; buffer age keeps repaints
correct. Measured live on Hyprland/NVIDIA (spread of a reload that commits 3 surfaces and removes
1): median 0.90 ms, max 4.21 ms before; 0.22 ms and 1.84 ms after. Rejected: batching every turn;
only a reload changes several surfaces' looks at once.

## 0398. `mantle check` probes hidden surfaces after the verdict

A hidden panel, popup or window is laid out shown to lint its cut shadows (#119, #128). The probe
runs the config's Lua with the surface forced open, and its effects are open-ended: geometry, a
consumed scroll request, an armed `pulse`, state written in a list's `each`. Probing inside the
sample passes let those reach the verdict: a valid config failed the check, and one probe's rect hid
another surface's cut. So the four sample passes run first and alone decide the exit code and the
errors, recording which surfaces each left hidden. Then each pass's data is pushed again and laid
out, and each hidden surface is laid out alone, its own instances only, under
`Scene::inspect_then_roll_back`: budget gate, `image_status` names, lint, rollback. A pass whose
replay fails marks its surfaces `not checked`. Cost: `on_change` handlers run twice when anything
is hidden. Debug, 30-surface config: base 0.55 s, after 0.44 s. Rejected: rolling back probes inside
the passes (Lua side effects escape any rollback); all hidden surfaces in one layout (one reads
another's rect); a second VM (the config's load and prints run twice; not measured). Ceiling: a
probe can still change another probe's warning; a VM per probe is the upgrade.

## 0399. Font-derived values carry the generation they were shaped in

A face landing no longer fans out to per-site fixes (#125). Each kept value that shaping produced
stores the font generation sampled before it was shaped, and its reader re-derives on a mismatch:
field draft wrap counts, a multiline field's top anchor (kept on the node with its wrap width and
face) and the vertical goal x. `Scene::sample_fonts` runs once per pass and per tick and drops every
solver tree when the generation moved. A field anchor set between passes takes the scene's last
sample, since an older stamp costs only one idempotent re-derive. A re-derive scales the px past the
anchor's row by new/old line height, then clamps to the rows. Text measures record whether glyph 0
went in, the only thing a later face changes, and `finish` returns that bit up the tree; a keyed
scrolling list marks those rows stale at each landing and voids the stale ones past its window, so a
landing never writes the shared scroll offset. That write is what broke #111's attempt across two
outputs, rollback, hidden lists and in-place wheels. Measured on a 1000-row list: resting passes
unchanged, ticks within 0–4 µs (about 3%) of base. Rejected: a registry the bump walks (misses values
off the visited tree and in rolled-back state); packed per-row bits (+10–15 lines for 1 B/row).

Amended by #133: glyph 0 is not the only thing a later face changes. A cluster whose face's cmap
lacks a character Parley counts toward coverage (a ZWJ, a thin space faked from a space) is stamped
like a box, without queueing a lookup; format characters outside the Inherited script, controls and
VS15/16 are skipped, as Parley skips them. A face joining a fontique family registered before the
current call is a restyle: a counter that moves only then is sampled on the worker with each reply
and stored per unboxed cache entry, so a restyle reshapes cached text once while a new family's
faces reshape nothing unboxed. Measured (debug): uncached shaping +4%, cache hits +4% median.
Rejected: clearing the cache on a restyle (a reply inserted after the clear stays stale). Keyed
lists' rows past the window keep pre-restyle sizes until shown (#141).
Amended by #141: the scene samples the restyle count with the generation (after it, as the worker
bumps it first), and a keyed scrolling list whose stamp's restyle count moved marks every known row
stale like a boxed one, so rows past the window void at that landing and rows before it once passed.
A new family's landing voids nothing unboxed. The restyle check sits inside the generation-moved
branch, but the scan that voids stale rows past the window runs on every measure, one pass over those
rows. Cost: one restyle turns every measured row past the window of every list into an estimate,
rows of other families included.
Amended after the release audit: the pass that voids rows past a keyed list's window has already
placed its room from the old sizes, so a measure that voids any owes the list one follow-up pass that
turn, through the short-window path. Only a voiding pass pays it; a list with rows no face covers
pays it at every landing. The shared scroll offset does not move. A cross-length change that moves
the placed room by over 0.5 px owes the same pass; a width tween owes it once, at settle, through the
scroll cell's layout readers, never by writing the offset (#150). Live: +1 pass per widening tween,
ticks unchanged. Six rounds that also kept a same-pass `reveal`'s row (freezing the lead, holding the
request in the memo, reserving it on the signal) each broke request lifecycles base handles
(rollback, removal, hide, second holder, wheel); that row is lost that turn instead, as ponytail.

## 0400. A protocol mismatch re-executes the installed `mantle`

Since ADR-0059 nothing restarts a Supervisor that stops, so exiting 76 after refusing a Renderer
(#63) left a session locked at that moment with no lock client (#104). After the same teardown, the
Supervisor execs the path `current_exe()` gave at start, with its argv (argv[0] as launched) and the
stdio it had before log capture; every other fd closes on exec, so a foreground re-exec drops fds a
launcher handed down (a wrapper's flock), which a normal start keeps. The path is read at start:
after an upgrade `current_exe()` reads "(deleted)" and `/proc/self/exe` runs the old inode. The new
Supervisor starts cold and relocks from the ADR-0060 marker, which a refused Renderer never touches.
`MANTLE_REEXEC_FROM` carries the protocol of the Supervisor that ran the exec; one started on its own
protocol exits 76 instead, bounding a half-finished upgrade to two execs while later upgrades still
re-exec. Lock gap: about 10 s plus a boot (5 s Renderer kill, 5 s session-process grace), derived,
not measured; the compositor's own lock screen shows meanwhile. Rejected: passing state across exec
(the marker carries the one fact that must survive); a lifetime "already re-executed" flag (a
long-lived session would lose the feature at its next upgrade).

Amendment, ADR-0445: a panic re-executes too, under a marker of its own, `MANTLE_PANICS`.

## 0401. Popups wait for their panel's first configure, except grabs

A `grab = false` popup whose parent panel is not configured yet is not created (#136). While a
popup holds `UnconfiguredParent`, or `HiddenParent` (a popup tracked before its panel is visited
before that panel's show), any surface's first configure marks the whole scene dirty; the
configure's size change alone would re-resolve only the panel. Cost: one full pass per surface
mapped while a popup waits on a parent that stays hidden; size-only configures cost nothing. A
`grab = true` popup opens at once, because ADR-0049 limits its serial to the input turn and a wait
would refuse it as `Unarmed` (#142). Rejected: carrying the serial across the wait, which widens
that window and cannot be checked against strict compositors here.

## 0402. Cross-app drops are taken only over `on_drop`, gated on the target, read off-thread

A surface accepts a `wl_data_device` drag only while an `on_drop` node is under it, with
`set_actions(copy, copy)` and mime preference `text/uri-list` > `text/plain;charset=utf-8` >
`text/plain` (#18). A drop on that target is read whatever action was negotiated: Hyprland 0.57
sends `action(move)` only before `enter` (SCTK discards it) and ignores `set_actions`, so a copy
gate refused every drop there (live), while wlroots and smithay send `drop` only for an offer
accepted with an action. `finish` follows only a good read while the offer and its node are alive.
`drop_hover(name)` is its own focused-registry signal, because `wl_pointer` events stop during a
drag; it re-hit-tests after every layout pass. Payloads: 64 KiB, 3 s, 256 URIs; `file:` URIs parsed
per RFC 8089 before decoding. Rejected: widening to copy|move (finishing a move lets a source
delete what was dragged) and accepting over `drop_hover`-only nodes (the drop would vanish).
Dragging out of the shell and the `mantle input drop` verb (#151) are not built.

## 0403. PipeWire param pods are walked for bounds before libspa decodes them

libspa 0.10.1's `PodDeserializer` trusts the sizes a pod declares: a Choice with child size 0
divides by zero, short String, Array, Object and Pointer pods underflow, an odd Pointer hits
`panic!`, an Array's length sizes `Vec::with_capacity` unread, and nesting is unbounded. Props and
device params come from any PipeWire client, and under `panic = "abort"` one malformed pod ends the
Supervisor and the lock screen with it. `audio/mixer/pod.rs` walks each pod the way
`deserialize_any` reads it and refuses those shapes at any depth (16 levels; real `Props`, `Route`
and `EnumRoute` nest four). 0.10.1 is the newest on crates.io. Rejected: reading the few
properties the mixer needs straight from the bytes, which rewrites every extractor that reads the
`Value` tree.

## 0404. Lock frames carry an acquisition id, decided at send time

`SetSessionLock { locked, id }` and `LockReport { id, outcome }`; `PROTOCOL_VERSION` 2. One
`LockPhase` plus a wanted bit in `capabilities/lock/session.rs`; `sync_lock` alone decides a frame,
sends only to a generation that replayed its snapshots and reported its first `CanLock`, and moves
the phase only after a successful enqueue. A report counts only when its (generation, id) names the
phase; a departed Renderer's report never settles recovery, so the replacement relocks. A departed
generation may still ask to lock; its other lock commands meet the stale filter. The marker is
written before every Lock and an unreadable one reads as set. Amends ADR-0385: the sleep inhibitor
is taken at boot; a replacement's `CanLock` starts unknown and `CanLock(false)` releases a sleep
only when idle. Rejected: the queued `SetSessionLock` channel, whose reports could not say which
request they answered (five patches in review, three new races); an EOF-drain gate for a dead
Renderer's late `Unlocked` (+65 lines against one extra password prompt, ponytail).

## 0405. The Supervisor kills a Renderer the lock waits on past a bound

20 s from spawn to the first `CanLock` while a lock or sleep is owed, 10 s from Lock to its answer,
5 s from Unlock to `Unlocked`; a lock frame that cannot be queued kills the same way. The killed
generation is marked so nothing more is sent to it, and its exit hands the lock to the replacement.
The Renderer reports `Unlocked` only after a `wl_display.sync` following `unlock_and_destroy`. A
config that loops forever otherwise left the session with no lock client and no way to unlock.
Deadlines slip by the loop's latency (ponytail). Rejected: no bound; a timeout inside the Renderer,
whose stalled loop cannot time itself out.

## 0406. MPRIS players are read through one typed signal drain, not zbus's property cache

zbus's property cache and generated getters decode every value as `zvariant::Value`, one 64-byte
`Value` per byte of an `ay`, and any session app can be a player. `mpris/changes.rs` runs one task
per player that owns its only signal subscription (one match rule: signals on the MPRIS path from
its unique owner, no args, so zbus never decodes a body to match it), decodes `PropertiesChanged`
and `Seeked` to typed fields, and wakes the forwarders through `Notify`. It awaits no call: zbus
queues 64 messages per rule and then stops reading the connection, and in tests 300 signals during
one call stalled it until the call timeout. A seed `GetAll` fills only fields no signal set; a
seek counts only for the track it arrived on. Rejected: a `GetAll` per change (two full reads per
wake, and a value a failed read missed was lost); a larger `set_max_queued` (moves the stall).

## 0407. The shaping memo is bounded by two byte totals, not one

Entries holding glyphs (painted, on-screen text) are dropped past 8 MiB; the whole memo clears
past 32 MiB or 4,096 entries, and an entry over a ceiling alone is answered but not kept. One
8 MiB ceiling over every entry was measured on hardware and rejected: 500 rows of 2,000
characters hold 13 MiB of measurements alone (a min-content measurement stores a line per word),
so it dropped the visible glyphs 122 times in 70 s and cleared everything 3 times at startup.
With two totals that list never clears, and resolve falls from about 500 to 43 ms per 30 s
(CPU 3.5 -> 2.2 %). Rejected: an LRU, which costs work on every hit. Narrow rows still reach the
entry cap first (#161).
Amended 2026-11-20 (#161): at the 4,096-entry cap glyph entries go first too; the memo clears
whole only if that frees under an eighth of the cap, so one walk of the map buys at least 512
misses. A 350 px list of 500 rows of 2,000 characters: resolve 552 -> 51 ms per 30 s, CPU 3.9 ->
2.4 %, peak RSS 3-4 MiB higher.

## 0408. Vector paths stay logical in the display list and scale at draw

A `Draw::Path` shares the node's commands and carries the build's scale; `PathData::bez`
multiplies each number by it as it reads, before any other arithmetic, so output is bit-identical
and the stub, arc and corner thresholds stay in buffer pixels. The old build deep-copied every
path at scale != 1 each pass, which also defeated `damage_since`'s pointer-equality shortcut:
100 paths of 250 points at 1.5 built in 73 -> 12 us, damage 20 -> 0.8 us. The scale is part of
the draw's equality, or a layer of equal buffer size reused a raster from the old scale.
Rejected: a per-node cache of scaled commands (a second copy of every path); a canvas transform
(moves those thresholds into logical units).
Amended 2026-11-20 (#165): `Draw::Text` carries the build scale for the same reason; its metrics
are logical, so a filter layer of equal buffer box at another scale compared equal and kept a
stale raster.
Amended 2026-11-20: `Draw::Shader` and `LayerShader` carry it too; a shader's `u_size`, outline
and radii are bound at logical size, so the same equal-box case kept a stale picture.

## 0409. Icon lookup narrows by GTK's `icon-theme.cache`, but always tries Scalable directories

A theme copy whose `icon-theme.cache` is version 1.0 and no older than the theme directory (whole
seconds, as GTK compares) only narrows which of its directories are tried; distance and base order
still choose. Directories of type `Scalable` are always tried, since GTK's updater never lists
`.svgz`, `.ico` or `.bmp` and hicolor ships `.svgz`-only icons. A missing name on a theme with
three parents costs 2.4 instead of 6.5 ms; 191,067 lookups over 10 installed themes resolve
identically. The file is user-writable: positional bounds-checked reads, `refuse_irregular`, loops
capped, any short read or out-of-range index falls back to the walk. Rejected: mmap (a truncated
mapping raises `SIGBUS`). Accepted: a file dropped into an existing subdirectory stays hidden until
`gtk-update-icon-cache -f`, as in GTK.

## 0410. A `process.run` pipe leaves epoll while a line arrives in pieces

Linux wakes an epoll waiter on every write to a registered pipe, so a child writing each field of a
line separately woke the Supervisor's I/O driver once per piece: a visualizer's 30 lines/s of about
517 writes each cost 1.85 % of a core in about 82 reads per line. `process/pipe.rs` reads
`process.run`'s stdout and stderr through tokio's `pipe::Receiver`. After a read that ends mid-line
it unregisters, waits 1 ms for the pieces to pile up, then reads them in one go; reads stay charged
to tokio's cooperative budget. Measured live: 1.85 % → 0.45 % CPU and 3 reads per line, at the cost
of 88 → 110 wakeups/s, 1–2 ms later delivery for lines written in pieces, and one register cycle per
`\r` progress update. Whole-line writers are unchanged. Rejected: the 1 ms linger alone (the pipe
stays registered, so parks rose 74 → 131 per line); a blocking reader thread (145 µs per line
against 120 µs).

## 0411. A path's literal `commands` is parsed once per declaration

A bound write re-resolved a `path` whole: 100 paths of 250 points with `shift` bound walked every
`commands` table for signals (501 tables each, past the 256-table scan budget, so never learned
plain) and parsed every command again, 84–89 ms a pass on hardware. At a declaration's second
resolve, the first a bound write causes, a literal `commands` that held no signal and whose parse
runs no Lua (no metatable on the list, a command or its `points`, checked with raw reads, capped at
4,096 commands) keeps paint's own parse; the resolve memo stores the declaration with that
`Tweened<PathData>` in place of the table, so the walk skips it and every reader sees one value.
Measured: 84 → 0.48 ms a pass and 99.5 % → 12 % of one core on hardware; fresh declarations and the
list benches unchanged. An in-place edit of such a literal is not reliably drawn. Rejected: a parse
cached by table address (a re-`:set` table keeps its address, #159); a separate probe parse (froze
getters, hid failing parses); caching at the first resolve (9 % slower for paths rebuilt each
pass); learning `tables_plain` from the first walk (changed every other literal on the node).

## 0412. A logind `sleep` inhibitor is published on `mantle.idle`, never gates idle

T3 Code holds `systemd-inhibit --what=sleep --mode=block` while its agents work, the same scope as
macOS `caffeinate -i`, and the user saw the screen lock and blank under it (#166). The gate keeps
matching only `idle`: a `sleep` hold (a backup, a build, a download) blocks suspend, and treating it
as `idle` would leave an unattended, unlocked screen lit for as long as it runs. Instead the
`BlockInhibited` watch that drives the gate also publishes `sleep` `block` holders, other than this
shell's lock-before-sleep `delay`, as `sleep_inhibited` and `sleep_inhibitors`, so a config can
show them or skip its own lock and blank. A newer `BlockInhibited` edge cancels the in-flight
`ListInhibitors` call, so a slow roster read never holds up a gate change. Rejected: gating on
`sleep` (the unlocked-screen case above); polling `ListInhibitors` (ADR-0139). Video stops
inhibiting when Zen leaves the foreground: Gecko's choice, outside Mantle.

## 0413. A retained subtree no written cell reaches is kept whole, behind a denylist

One written signal re-resolved, re-prepared and re-finished its whole surface instance. Each
eligible `ResolvedNode` now carries a bottom-up memo of the cells read under it, its pass stamp and
whether its text shaped glyph 0; in `prepare` and `keep_item` a retained child whose declaration,
site, flow axis and solver node match and whose cells were not written since is kept whole, and
`finish_kept` reads its solved rects back so a moved subtree still publishes geometry and hover.
Measured on the laptop, headless: a 50-chip bar 0.161 → 0.067 ms a pass, a 500-row list with a
clock 1.56 → 0.60 ms; on hardware `heavy-shell` busy −8.4 % a pass. Eligibility is a denylist of
states and properties (`animate`, `scroll`, `textfield`, wrapped or elided text, dissolve, tweens,
movement, windowed lists, leavers, dropped values, hidden): any new per-node step in `prepare`,
`resolve` or `finish` that reads more than the node's own cells must join it. Font landings,
rollback and VM reloads drop every solver node, so nothing is kept on those passes. Rejected: a
node-kind allowlist (the hazards are per state and property, not per kind); an undo log in place
of the rollback clone (#154: 0.8 % of a frame on hardware, needs `prepare` restructured).

## 0414. The Supervisor also hosts `org.freedesktop.PowerManagement`, forwarding holds to logind `sleep`

Amends ADR-0231, whose note that browsers reach `org.freedesktop.PowerManagement.Inhibit` only when
`ScreenSaver` is unowned is false: Zen asked it right after a successful `ScreenSaver.Inhibit`, then
fell back to the portal, which `xdg-desktop-portal-gtk` rejects for anything but idle (#166), and
Chromium's `kPreventAppSuspension` falls back to it whenever `org.gnome.SessionManager` is unowned.
The same session connection now claims both names with `DoNotQueue` (a failed claim removes its
export) and one departure watcher releases a leaving client's holds in both. A PowerManagement hold
takes the shared logind `Inhibit("sleep", "block")` fd through the same machine and caps as
ScreenSaver (16 a client, 64 in all) and publishes in `sleep_inhibitors`, never closing the idle
gate (ADR-0412). Both services check `NameHasOwner` and publish under the hold mutex, so a hold from
a client that already left is refused and pushes stay in order. The departure stream drains into an
unbounded queue, so a burst cannot stall zbus's 64-message reader. Current Firefox skips this name
for background audio and asks the portal directly; that path stays rejected outside Mantle. Rejected:
a second connection or inhibit machine; gating idle on these holds.

## 0415. Saved NetworkManager profiles get their own `network_profiles` payload, written with `Update2`

Push dedupe compares whole payloads (ADR-0037), so profiles on `network` would ride every
signal-strength tick: with 1 Wi-Fi device, 20 access points and 15 profiles, merging grows `network`
from 2187 B to 7915 B and parse plus serialize per push from 104 µs to 359 µs (headless debug). One
worker feeds both, as for `audio` and `audio_levels`; the actions stay on `mantle.network`.
`update_profile` merges the edit into `GetSettings` and writes it with `Update2(TO_DISK |
NO_REAPPLY, {version-id})`, which keeps secrets and refuses a concurrent edit (retried once). It
drops each legacy twin (`dns`, `addresses`, `routes`) whose replacement is present: the daemon
prefers it, and on 1.58.1 legacy `dns` lost a DNS-over-TLS server and legacy `routes` a route's
`table`. Below NetworkManager 1.44 edits fail. Rejected: `UpdateUnsaved` + `Save` (no conflict
check); raw keys in Lua (untyped `au`/`aay` encodings).

## 0416. `taper_start`/`taper_end` build their own variable-width outline, filled

kurbo's stroker and femtovg's both take one width per stroke, so a taper can't reach them. A tapered
run is offset on both sides at a width that rises linearly with arc length from a 1-device-px tip,
joined per `stroke_join` and capped per `stroke_cap`, and the closed outline is filled with NonZero.
Width follows arc length, not vertices, so an extra collinear point changes nothing. The inside of a
bend meets at the edges' offset intersection when both edges are long enough, using half-angle norms
(`|a − b|`, `|a + b|`) so an exact or rounded 180° reversal never takes the miter shortcut. The ramp
starts at 1 device px, not 0: femtovg's fill fringe insets half a pixel and smears a thinner sliver
past the tip. Tolerances and the tip follow the canvas transform up to 64× (`ponytail:`), which bounds
flattening under nested `scale`. Runs that end where they began keep femtovg's stroker. Rejected: an
outline computed in Lua, which loses `trim_*` and stroke animation.

## 0417. `fit = "tile"` repeats from the box's top-left at one image pixel per logical px

Reverses ADR-0055 item 3 ("no tile without a caller"); #174 is the caller. A tiled image gets its own
texture slot, keyed at a fixed edge and uploaded with repeat flags, instead of a box-sized one; its
stored edge is capped at 2048 px (16 MiB, as `MAX_SAMPLER_EDGE`), animation frames included.
`source_blur` is in logical px and wraps at the tile's edges: three box passes that read modulo the
tile, with `fast_blur`'s box widths, so a tile blurs as a fitted picture does and memory stays one
tile plus one line. A cross-fade between tiled pictures runs in the image shader with `u_tiled`, so
opacity stays monotonic. `capture.fit` refuses `"tile"` (CaptureFit is its own type). Rejected: a
background-image layer on boxes (a tiled `image` as a rect's first child, with its radius, already
is one) and nine-slice (no caller). An SVG tiles at its document size.

## 0418. A box `shape` takes holes; their union is subtracted with `linesweeper`

Amends ADR-0348 item 1: after the outline, closed contours whose `M` sets `hole = true` are cut
from it. Fill, border, shadows, clip, hit testing, the blur region and `mantle_sdf` follow the cut.
Opposite winding alone failed where holes overlap or cross the outline (winding −1 still fills under
NonZero), so each hole is first resolved by its own nonzero rule, then their union is subtracted
with the `linesweeper` crate (0.5, pre-1.0; user approved). The result is cached per shape for the
last two logical sizes and shared by scaled copies (26 µs a miss, 0.33 µs a cached `contains`). A
border or inset shadow wider than the gap beside a hole is cut to the shape. `mantle_shape` separates
loops with `(1e9, 1e9)` break points; the SDF keeps the 42 biggest loops by area, so at most 41
holes parse. `catch_unwind` around linesweeper was rejected: release builds abort on panic, and the
Supervisor restarts the Renderer (ADR-0058).

## 0419. Dashed borders cut their gaps out of the solid border, offscreen

`stroke_dash` on `path` uses the renderer's own dasher: `kurbo::dash` came out about net 0 lines once
zero gaps merge and a dash across a closed subpath's start stays one dash. Over about 65536 dashes,
or with a pattern summing to 0, the stroke is solid. `border_dash` paints the ordinary solid border
offscreen and erases each gap with destination-out, so radius, corner shapes, `shape`, voids,
per-edge widths, colours and gradients stay the solid painter's. Each gap is built from that
painter's geometry (snapped box and widths, its corner split, a `shape`'s outline and inset), sliced
into convex pieces and summed into a mask, since femtovg antialiases exactly only a single convex
fill. The pattern is measured once from the top-left corner, so colours never move dashes. Cost: two
scratch targets per dashed border until the frame flushes, about 640 MiB for ten 4K-sized borders
(`ponytail:`). Rejected: stroking the border's centre line at each edge's width, which spilled past
the silhouette at unequal corners and painted translucent corners twice. With `taper_*`, each dash
tapers on its own until #176.

## 0420. A polkit password is bound to the request it was typed for by an engine-stamped id

A polkit password answered whichever challenge was open when its `SecureSubmit` reached the
Supervisor, so a challenge cancelled and replaced between Enter and arrival, while the user typed,
or by an identity switch, let the password approve a request the user never read. The Supervisor
now publishes `PolkitState.request_id`, rotated per challenge and per `select_identity`, and refuses
a submit whose id is missing or stale before PAM starts or hears it. The Renderer stamps the current
id when it focuses a polkit field and re-focuses the field when a snapshot brings a new id, which
scrubs anything typed. Unlike `bluetooth/pair` and `network/vpn_secret`, whose configs pass the
request in `name`, polkit configs change nothing: their static `secure_submit` also starts the
agent. Rejected: requiring `name = polkit.request_id`, which would refuse every existing config's
scene.

## 0421. Offscreen paint targets are cleared on the GPU before use

FemtoVG 0.27 uploads zeroes when allocating an empty texture. On the RTX 3080, attaching those
textures for the first rotating-text frame spent 134 ms across 78 calls to
`glFramebufferTexture2D`. Immutable storage with the same upload still took 140 ms. Omitting the
upload brought attachment time down to 6 ms. Allocate scratch targets with GLES3 immutable storage
and clear them through a framebuffer so even pooled padding starts transparent. Mantle owns the
native texture names and frees them with their femtovg images. Keep the old upload path for assets
that supply pixels.

## 0422. An inline GIF presents frame zero before its animation finishes decoding

A full-screen GIF held the renderer for 178–187 ms at first paint. With `async = true`, the
surface committed in 35–36 ms but could show an empty image. For inline `image` GIFs, decode and
upload frame zero on the paint thread and queue the full animation in the existing pool. Playback
starts when the deltas arrive. This decodes frame zero twice and can hold it longer on a cold
load, but the first paint already has the right pixels. A later decode error leaves that frame
visible. Keep explicit `async = true` fully asynchronous.

## 0423. A toplevel's configure queues its paint for after the next resolve

A window instance resolves at the first output's size until its first configure. The configure
handler used to paint at once with that layout, so a 1040×640 window on a 3440×1440 output showed a
3440-wide layout clipped to its buffer. The correct frame came on the next turn, and its cold paint
held the frame callback for 153–156 ms. Now the handler records the size and marks the surface
stale, and the main turn resolves and then paints. A configure that repeats the current size only
publishes toplevel state. On the RTX 3080 the first buffer moved from 29–31 ms to 46–50 ms after the
toggle, but the first correctly laid-out buffer moved from 187–188 ms to 46–50 ms. Rejected:
resolving inside the configure handler, which runs once per configure instead of once per turn.

## 0424. Indexed animation replay reuses a single RGBA buffer

After ADR-0422 moved GIF decode off the paint thread, replay expanded the same 86 frames with the
same upload sizes, but palette expansion rose from 0.146 to 0.388 ms per frame on the RTX 3080
desktop. Each indexed delta had allocated and filled a fresh RGBA buffer. Reuse a single buffer
across the renderer's animation textures, sized to the largest indexed delta expanded so far.
Cache trimming releases it once painted lists pin no animation or its capacity exceeds the
display-derived texture budget. Full-screen repaint dropped to 0.435 ms per frame over three
rounds. Keeping every delta expanded would give up the host memory saved by ADR-0235's indexed
pixels. The worker still delivers the animation after the first frame is visible.

## 0425. A transformed text raster takes a pooled size class (amends ADR-0370)

ADR-0370 kept every raster femtovg samples off texel centres at its exact size, so text under a
rotate or scale tween took a new texture whenever its box or quantised scale moved: in
`tools/heavy-shell`'s effects window, 133 allocations and deletions a second, all from this site.
The raster has a one-em transparent margin, so it now takes a 64 px class like the other targets,
clears the whole texture, draws scissored to the used top-left and composites that part. Sampling
past the edge reads transparent, as `CLAMP_TO_EDGE` would; ink overflowing the margin is cut at the
used edge as the exact-size texture cut it, and softens against the clear slack over half a texel. A
kept raster records its used size, because two scales can now share a class. RTX 3080, effects
window: 52.2% to 47.8% of a core at the same 165 frames a second; pooled targets held 3.4 MiB before
and after, kept layers 0.8 to 0.9 MiB. ADR-0370's rejection of a cleared slack stands for other
targets, whose edges are not transparent.

## 0426. A layout tween inside a fixed-size box relays out that box alone (amends ADR-0145)

A running `width`, `padding` or other layout tween made every tick re-prepare and re-solve its
whole surface, so one progress bar's fill in a long window paid for every row each frame. A box
whose `width` and `height` both reach taffy as pixels keeps that size whatever its content does:
`taffy_style` gives every item no shrink and no automatic minimum. A stretched axis reaches it as
`auto` and sizes from the parent, so the check reads the solver's style, not the declared size. So when every running layout tween of a tree
sits inside such boxes, the tick prepares and solves each outermost one as its own taffy root at the
size it holds, puts it back at the place it had, and advances the rest as the paint-only tick does.
Anything else takes the full relayout: a scroll or a `list` on the way to the box (they read their
descendants' extents), a box that moves or leaves, or one that comes out another size. The root
solve leaves the box's taffy location at its margin, and taffy keeps no public setter for it; its
ancestors stay dirty, so the next full solve places it again, and a box with a `move` is excluded
because `prior_position` reads that location. A 300-row window with one tweening bar, timed headless: 190 to 36 us
a tick. `tools/heavy-shell`'s effects window, where eight boxes tween at once: 47.4% to 46.4% of a
core.

## 0427. A box with a gradient femtovg rebuilds each flush draws from a kept raster

femtovg 0.27 turns any gradient but two stops at 0 and 1 into a texture and frees it at the next
flush, so a striped or conic `background` or `border_color` was rebuilt every frame the box was
repainted: about 11% of a core on `tools/heavy-shell`'s effects window. Such a box now draws once
into a pooled raster of its clip, kept per command in the layer cache, and composites that until
its command changes. It is kept only once its command repeats from the surface's last paint, so a
gradient that changes every frame stays direct. A box rastered while its layer's effect animated
stays kept, unread, once that layer settles, ready for the next animation. Only where the raster lands texel on pixel (`aligned`), at full fade, and up
to a quarter of `LAYER_BYTES`; anything else draws directly. The cost is pixels: the gradient's
dither follows the raster's pixels rather than the surface's, and a translucent layer rounds once
more, so a cached box is within two colour steps of the direct draw (in the test's translucent-only
box, 73 of 12,000 pixels two off, 1,618 one). Rejected: baking gradients into 1-D image strips (no
dither anywhere, seams on a conic) and patching femtovg. Effects window, 4 A/B pairs: 46.6% to
43.7% of a core; with every width-tweened card also carrying a striped background, 3 pairs: 45.8%
to 43.7%. Keeping only a repeated command, its own A/B: 43.6% to 43.3%, and 44.1% to 42.8% on the
striped variant.

## 0428. The pacman check syncs through `checkupdates` (supersedes ADR-0276 point 1)

ADR-0276's `curl` sync reimplemented `pacman -Sy` and drifted from it: it never fetched
`<repo>.db.sig`, so a repo with `SigLevel = Required` failed every check with `missing required
signature`. `CHECKUPDATES_DB=<sync root> checkupdates --nocolor` now syncs and lists the upgrades,
so pacman itself downloads with its own config, mirrors, signatures and timeouts. The `-Sddp`,
`-Si` and `-Qm` reads stay, against the same root. The check's lock goes to `checkupdates` as stdin,
as it went to `curl`, and a `db.lck` found under that lock is removed as stale.

Cost: `pacman-contrib` and `fakeroot` (outside `base`, though every AUR builder has it) become
dependencies, and `checkupdates` discards pacman's stderr, so a failed sync reads only `Cannot fetch
updates`. Rejected: fetching `.sig` in the `curl` path (~60 lines, and the next pacman.conf
feature would drift again); `unshare --map-root-user pacman -Sy --disable-sandbox` (no new
dependency, 0.7 s warm, but fails where unprivileged user namespaces are off and owns pacman's
sandbox flags that `checkupdates` tracks upstream).

Amendment: the check no longer takes a lock of its own or removes a stale `db.lck`. `checkupdates` removes
the lock as it exits, so one check fails and the next works. `-Sddp` alone now gives size and repository.

## 0429. The AUR check asks the helper's `-Qua` (amends ADR-0250 point 3)

ADR-0250 checked the AUR natively (`-Qm`, IgnorePkg through `fnmatch`, one `curl` POST to
`rpc/v5/info`, `vercmp` per package) and rejected `-Qua` because it "needs a helper just to look".
The check has since run only with a detected helper, so that reason is gone. `<helper> -Qua --color
never --dbpath <sync root>` now lists the upgrades against the dbs `checkupdates` just synced, with
the helper's own IgnorePkg and devel settings, the ones its `-Syu` applies. About 110 lines go.

Both helpers exit 1 with no updates; an error writes stderr, so exit 1 with stderr fails. paru can
exit 0 when every line is `[ignored]`, so stdout decides: lines ending `[ignored]` drop, and yay's
trailing age tag (`[61d18h]`) is skipped. Verified on yay 13.1; paru from its source only.
Rejected: `--nodevel` for paru (yay has no such flag, and `-Syu` builds devel packages anyway).

## 0430. Shader `images` entries decode on the workers and hold their last texture until they land

ADR-0387 kept shader samplers inline for a complete first frame. An inline decode runs on the
thread that runs config Lua and paints every surface, and an 8K JPEG held it 243 to 305 ms (#208),
so a wallpaper shader froze the shell on every switch. Samplers now queue on the decode pool. A
pending one binds what that sampler last bound, keyed by node, shader role and name, pinned by
`trim` until the new file lands; with none it binds the blank a missing file gets. A failed file
binds blank rather than hide the failure behind the old picture. A landing damages only the shader
draws sampling that file, noted per surface, and a layer whose paint met a pending decode is not
kept (`ImageCache::waits`). A request a full pipeline refuses is noted the same way, so the owed
repaint draws it again. Holds go with their node after a pass, the capacity bound skips them, and a
closed surface's decodes are cancelled at teardown. Cost: a first draw is blank for the length of its decode. Rejected:
blank on every switch, which trades the stall for a flash; an `async` option, which leaves the
default freezing.

## 0431. A secure field's slots are chosen at paint (extends ADR-0064)

`mask_slots` draws a config's own nodes per typed character (#220). It builds `empty`, `filled` and
`cursor` for every slot on each resolve, so the scene, and all Lua can read from it, is the same for
any count; paint alone picks which show. Three rules keep it so. Paint builds every slot and drops the
unlit ones, since building only the lit ones let list cost follow the count. A fade's frame callback
repaints without a tick, because a tick can reach Lua and would time each key. Painting laid-out text
never looks up a font, because a font that lands re-runs the config. Templates are raw copies checked
against an allowlist of kinds and properties, so a new property is refused until someone checks it;
one returns 64 nodes at most and a fade lasts 1 s at most. Levels are wiped with the secret.

Known: rasterizing the lit slots still follows the count (12 plain slots: 95 µs dark, 122 µs lit), and
`fade` spreads one key over several repaints. Both show in `os.clock()`.
Rejected: a `filled` signal, or one node per typed character; both hand Lua the length.

## 0432. A drag out offers copies within the pipe's size, and retries niri's silent popup refusal

`on_drag_out` returns the payload once the press has moved 8 px (#18), rather than being a bound
property (rebuilt every pass, for a drag that rarely comes) or a call inside `on_drag` (each config
writes its own threshold). `on_end` says `"dropped"`, not `"copied"`: Hyprland 0.57 reports success
for a receiver that never finished. Copy is the only action: offered copy and move, Hyprland tells the
receiver "move" and the source nothing. Payloads over 64 KiB are refused, since the clipboard writer
gives up after 3 s: a receiver that waited 4 s got 64 KiB of 8 MiB and still finished.

`start_drag` wants the press's serial on wlroots and, inside a grabbing popup, the serial that opened
it on smithay (smithay#1845), which refuses without `cancelled`. So the press's goes first, and motion
or a leave after a `wl_display.sync` answers means a second try with the other. Neither compositor
sends `popup_done` after a drag, so the engine closes a grabbing popup itself. The picture is the node
drawn without its transform: a buffer sized to the transformed box would still cut shadows and blurs.
Not built: the FileTransfer portal for sandboxed receivers, move, touch and tablet drags.

Amendment, ADR-0433: asking for the session lock ends a drag, and none starts until it is gone.

## 0433. Window ids carry the capture id, and a locked session captures no window

`capture { window = id }` needs the window's ext-foreign-toplevel identifier, while `mantle.windows`
ids came from each compositor's own IPC (#13, #16). niri's identifier is its window id already. sway
1.12 and mango 0.17 report both, so their ids are `native:capture`; an empty half means the
compositor gave none, and capture refuses it rather than guess. Two windows with the same title and
app id always showed the right one. Rejected: a second Lua field, which spells one window twice;
matching by title or app id; cropping the output, which shows whatever covers the window.

sway and niri go on serving windows while the session is locked, so a `capture` on a lock surface
showed them live. From the lock's request until it ends, Rust pauses every window capture, drops its
picture, and ends a drag, whose picture niri draws over the lock. It is a privacy rule, so there is no
opt-out. Output capture is untouched: a lock screen may blur the desktop it took before locking.
Not built: labwc and river, which report nothing exact until wlr-protocols !141.

## 0434. A finger is the left button

Mantle never bound `wl_touch`, so a finger did nothing on Hyprland and niri and was a mouse that could
not scroll on sway and mango (#17). One finger now drives the paths `wl_pointer` reaches, so a config
written for a mouse works: a tap is a left click, 500 ms still a right click, 8 px along a scroll
container scrolls it, any other move drags. Over a scroll container the press waits until the finger
shows which it is, or every scroll would flash a press.

Rejected: `on_long_press`, `on_swipe` and `on_pinch`, a second vocabulary for what a mouse already
does; touchpad swipes in Lua, which niri keeps and Hyprland acts on at the same time; settable
thresholds and a `drag_axis`, until a config needs one. Horizontal scrolling has its own `on_wheel_x`,
because `on_wheel` would be called with 0 steps, which a handler testing `steps > 0` takes for down.
Cost: a finger never hovers, so sway and mango lose the hover their pointer emulation gave it.
Hyprland never sends `cancel`, so there a taken finger's drag lasts until the next touch.

## 0435. Screen changes are undone unless kept

`mantle.outputs` changes a screen's mode, scale and on or off state (#9). A config cannot do this
safely itself: a bad mode hides the button that would undo it, and a countdown in Lua dies with the
Renderer. So the Supervisor holds it, and journals what it owes for the next Mantle in the session.

1. A `set` is undone after 15 s without `keep`. The time is fixed.
2. An undo is owed only while the unconfirmed change shows. It ends when a later read shows the old
   state, or anything else, which is then someone else's change and wins. After about five tries in a
   minute it stops with an `error`. "Never drop an undo" was tried first: one the screen refused was
   retried forever.
3. No action of ours, nor an unplug after it, leaves only dark or blanked screens, unless blanking them
   all was the request. This is hard-coded: Lua cannot fix a desktop nobody can see.
4. `keep` writes Mantle's own file, at a path the config names, and never the compositor's config.
   Mantle applies it at start, on a plug-in and after a config reload.

Rejected: an include file in each compositor's syntax, four formats to write and one line the user has
to add; and trusting a reply, since niri and Hyprland answer `ok` to a mode the screen never takes.
Known: `power` does nothing on niri, which blanks only all screens. A blanking is not in the journal.

## 0436. An AUR update is one approval, scoped to a system unit

polkit keeps an approval for 5 minutes and nothing renews it, so an AUR helper whose upgrade or build
ran longer asked again and waited, often for hours. Now one `pkexec systemd-run` starts the helper, as
the user, in `mantle-update.service`, and a rule passes the root steps it starts from there.

1. The unit name is the proof of approval: only root can create a system unit. polkit reports a
   caller's unit only when the caller reaches it over D-Bus, so steps use `systemd-run`. A step through
   `pkexec` was tried first and refused.
2. Code run by a PKGBUILD can take root through a step until the unit ends. It is about to be installed
   as root anyway. `NoNewPrivileges` closes the setuid programs, and stopping the unit kills what a build
   left behind.
3. Without the rule, outside `wheel`, or with paru's `Chroot` or `LocalRepo`, whose root steps leave out
   `--sudoflags`, the helper calls `pkexec` at every step as before.
4. The unit must never get `Delegate=`: systemd would then let any process of the user join it.

Rejected: raising polkit's `ExpirationSeconds`, which is global and still a timer; a root helper of our
own passing commands to pacman, which is more privileged code for the same power.

## 0437. A notification stays open for its sender while the history holds it

`NotificationClosed` at expiry broke every history action. Electron, Chromium and the GTK portal drop
their record on that signal, so a later `ActionInvoked` reaches nobody; an Electron 44 app on a private
bus with a stand-in daemon confirmed it. The spec also invalidates a closed id, and `persistence`
promises to keep a notification until the user or the sender removes it.

1. Expiry sends nothing for a kept entry. Whatever removes it sends the close. A transient entry still
   closes with reason 1.
2. A stopping shell closes what it holds, with reason 4. libnotify does not notice the server leaving,
   and ids restart at 1, so an app could answer a click on another app's notification. A crash still
   skips this.

Cost: `notify-send --wait` or `-A` without `-t` runs until the entry is removed.

Rejected: removing the actions at expiry, as KDE does, which makes the history read-only. GNOME and
SwayNC keep the notification open, as here.

## 0438. A sender that quits takes its notification's actions with it

An action is a signal to the connection that sent the notification. Once that is gone the button in
the history does nothing, and pressing it removes the entry as if it had worked.

The server keeps each entry's sender and, when that connection leaves the bus, clears its actions,
default action and reply. The entry stays. KDE does the same; GNOME removes the notification.

Cost: a script that sends with one program and listens with another loses its buttons, because the
bus cannot tell it from an app that quit.

## 0439. A notification's action carries an activation token

Under Wayland an app cannot raise itself without an `xdg-activation` token, so a clicked notification
left its window behind. GNOME, KDE, mako and SwayNC send one in `ActivationToken` before `ActionInvoked`.

1. The Renderer asks for the token, since only it has the click's serial and surface. It asks in the
   same turn, before the popup can close, and names the surface only while it has focus: wlroots refuses
   the token otherwise, and Sway focuses only for a token that names one.
2. The command goes at once and the token follows in its own frame, so later commands keep their order.
   The Supervisor waits up to 500 ms, then sends the action without one.
3. A call with no input behind it gets no token: a timer must not take focus.
4. The compositor's own policy stands. Hyprland marks the window urgent unless `misc:focus_on_activate`
   is on.

Rejected: focusing the window through each compositor's IPC, which needs a guess at which window the
notification meant and overrides the user's focus policy.

## 0440. Mantle is a greetd greeter, not a display manager

greetd keeps PAM as root, sessions and seats. Mantle speaks its IPC through `mantle.greeter`, and answers
take the lock's secure path, bound to the login they were typed for (ADR-0420).

1. PAM starts at the first submit, not when a user is chosen: cancelling at a prompt counts as a failed
   password, and pam_faillock locks after three. `begin()` starts it early for a fingerprint.
2. An empty answer goes only to a prompt PAM shows, for the same reason.
3. A config starts only installed sessions, by id. A custom command needs a session file.
4. Under greetd, root alone may edit the config, the session files and every directory above them. Rust
   enforces it, because whoever edits them runs commands as everyone who logs in. A sticky group-writable
   directory above them passes, for `/nix/store`. A bad config stops Mantle; a bad session is skipped.
5. Requests time out after 30 s, except while PAM may wait for a person. greetd cannot cancel a running
   fingerprint scan, so the guide keeps that scan to one try of 10 s.

Rejected: commands from Lua, as Quickshell allows; checking only that the greeter's own account cannot
edit the config, which lets another user fake the screen; the `greetd_ipc` crate, which leaves the
password in heap nothing scrubs.

## 0441. A failed evaluation keeps the last `on_change` handlers

ADR-0115 cleared handlers before an evaluation so they never pile up, and after a failed one so half a
config never runs. That also silenced the shell still on screen: a config that locks from
`mantle.clock:on_change` lost auto-lock until the file was fixed. Idle thresholds already came back.

1. Handlers are set aside before the evaluation. If it fails, its own are dropped and the old ones return,
   with the state writes they had not heard yet. If it succeeds, the old ones go, even when it then fails
   to apply.
2. The failed evaluation is no change of its own. It counts as writing every cell, so a derived signal
   unwritten before it is read again on return, or a map that answers the same table would fire.
3. What they read returns with them: every named state's value, after the failed run's children are killed
   and had their `on_exit`; every global; and the loaded modules, so `require` of a module loaded before the
   save neither raises on the broken file nor loads a second copy. One first required later reads the file
   as it is. States, globals and modules only the failed run made are forgotten.
4. They return before the rescue push, so a kept `mantle.rescue:on_change` hears the failure.

Not kept: timers, actions and `process.run` children. The children are killed before the evaluation and
cannot come back. So a kept handler can be worse than a dropped one: an idle count that an interval or a
child resets loses its reset, and the screen can lock during use. Accepted, because the other way it never
locks; `mantle.idle:register_threshold` has neither fault, since both its callbacks survive. Tables the
failed run edited in place and its `mantle.clock:configure` calls persist.

Amendment, ADR-0444: this now covers a refused apply and every registry, timers, actions and `process.run`
children included, so "Not kept" and the end of decision 1 no longer hold.

## 0442. An install's log is all anyone knows of it

A shell restarted during an install showed nothing: it cannot wait on a process it did not start. Now an
install runs while `install.log` is locked and has no end line, `mantle: exit CODE TIME`. The installer
inherits the lock; an `sh` around it writes the line, since only a parent learns the exit code. The shell
that started an install and a later one read the log alike.

The `sh` has to outlive the shell, and systemd kills a stopped service's whole group, so a shell run as a
service needs `KillMode=process`. Without it progress survives, because the root installer keeps the lock,
but the result is lost. A leftover process that holds the lock of a log with no end line reads as an install
until it exits.

Rejected: a systemd unit per install, which needs systemd; a pidfd, which cannot tell how an install ended
before it was opened; a scope for the `sh`, more code for a service setup one setting fixes.

## 0443. Lua 5.5, with the collector run by the main loop (supersedes ADR-0372's credit)

lua.org releases no more 5.4. In 5.5 `LUA_GCSTEP` takes a `size_t` and only takes credit away, so ADR-0372's
negative step became a forced step in every getter: a small pass went from 0.21 to 0.59 ms.

1. The collector is stopped while budgeted code runs. The main loop spends up to 0.5 ms on a due cycle after it
   flushes a turn, and polls without waiting until the cycle ends. A heap at 3x what the last cycle left is
   collected when a budget closes; past it in code under no budget (`shell.lua`, callbacks), the instruction
   hook hands pacing back to Lua until the next budget.
2. `luaL_pushresult` steps the collector for each large string even when stopped, so the step multiplier is 1%
   outside the slices.

Pass p99 against 5.4, by live heap: 3 MiB 1.7 to 0.27 ms, 12 MiB 9.4 to 2.0 ms; equal CPU, peak heap up to a
third higher. Rejected: stop and restart around each budget, which zeroes the debt (ADR-0290). ponytail: one Lua step
marks a whole table or frees a whole run of new garbage, so a slice reached 9.5 ms at 12 MiB.

Amendment: each slice holds a new table, so Lua's sweep stops there and cannot free a whole run of garbage in
one step: longest slice at 12 MiB 6-7 to 0.7 ms. Garbage made during a cycle no longer counts as live; counted,
it let the heap of a loop with no idle time drift up (peak 28 to 20 MiB), and the earlier cycles cost about a
tenth more collector CPU, a third more at 4x the garbage. A finalizer that writes a signal between frames owes
a pass.

## 0444. A reload is one transaction (amends ADR-0115, 0158, 0203, 0441)

A broken save left the shell on screen without timers, actions or children, or with half of the new config's.

1. What the shell on screen registered, its queued requests, states, globals, modules and store defaults are set
   aside before the evaluation, out of its reach. They go when the apply succeeds and come back when anything fails.
2. Commands and file work are held until the apply; files start first, so a program is not started ahead of the
   file it reads. Capability starts are not held: they only read, and the next good save wants them.
3. The old children end at the apply, before the new ones start. Their `on_exit(nil)` therefore follows the new
   top level: run earlier, it would tell the old closures that a living child is dead, and a failed save cannot
   undo that. So an exit that clears a flag must check that the flag is still its own. Timers it arms are dropped.
4. A first evaluation commits before its apply, since each surface fails alone at startup.

Rejected: staging new registrations beside the live ones, where a handle the old run left in a global still
reaches the live set. Tables edited in place are not undone.

## 0445. A panicking Supervisor re-executes itself in place (amends ADR-0059, 0060, 0400)

Release builds abort on a panic, so one in any capability ended the shell, and a session locked at that moment
was left with no lock client and no way to type the password.

1. The panic hook executes the start's path and arguments under the same pid, or `/proc/self/exe` if that path
   is gone. Only the panic count, the pid and the first start's time pass on, in `MANTLE_PANICS`; one that names
   another pid is ignored, so a value set by hand ends nothing.
2. The new image kills the old Renderer first, because the compositor refuses a second lock client, and relocks
   from ADR-0060's marker. The other programs the old image started get 5 s to end, and new ones wait for them.
   Children older than the first start are a launcher's and stay.
3. The fourth panic in a row, each within 60 s of a start, and any start that fails after a panic wait 30 s. It
   never gives up, as ADR-0058's brake does not: nothing else would bring the lock screen back.

Measured in a headless compositor, release build: lock screen back in 0.5-1.1 s, and the password unlocks.

Rejected: unwinding, which keeps a half-updated Supervisor holding the lock. Not covered: fatal signals such as
SIGSEGV, and a suspend during the restart, which is not held for the lock.

## 0446. Lock state follows every keyboard's LEDs, except around a hotplug (amends ADR-0034.2)

Locks came from the first keyboard with lock LEDs. For each new keyboard the kernel sets the LEDs of all of them
to the text console's locks, and niri corrects only the new one. RustDesk replaces a uinput keyboard every hour,
so LEDs changed and disagreed with no key pressed.

1. A lock changes when any keyboard's LED does. After a device with LEDs comes or a keyboard goes, LED changes are
   ignored until they held still for 250 ms, and the locks stay. With no keyboard left from before, the LEDs then set them.
2. At the start the newest keyboard wins: on niri only its LEDs are sure to be right.
3. Values come from sysfs, polled every 250 ms. `EV_LED` only makes the read immediate: a remapper's grab
   silences it for everyone else, while the compositor still sets the LEDs. A changed LED
   counts once it held for 50 ms, because the kernel turns a keyboard's LEDs off milliseconds before it removes them.

Rejected: preferring keyboards outside `/devices/virtual`, whose LEDs are the ones the kernel reset. Compositor
state: `wl_keyboard.modifiers` reaches only the focused client, niri and sway report no locks, and Hyprland
announces no change. Advising the `input` group, which opens every keystroke to the user's programs.

Known limits: a press that leaves an LED as the reset left it goes unseen, as on Hyprland after a hotplug; so
does one in the 250 ms, or in the 50 ms before a hotplug, which adds up while a device keeps reconnecting. A kernel
stalled for over 50 ms while it removes a keyboard still publishes its LEDs off. A switch to a text console publishes its locks, and a remapper that lets go of a keyboard
can reset the LEDs too. A kernel without `CONFIG_INPUT_LEDS` has no locks.
