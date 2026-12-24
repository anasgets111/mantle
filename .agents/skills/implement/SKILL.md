---
name: implement
description: Build one planned Mantle slice against the docs and ADRs, test-first at agreed seams, then review. Use when the user says implement, build this slice, start the slice, TDD, red-green, test-first, work on this issue or let's do it for a planned Mantle feature.
---

# Implement

Build the slice against the user docs in `docs/` (start at `docs/introduction.md`), the relevant `DECISIONS.md` entries and the `CONTEXT.md` terms. `docs/roadmap.md` lists what is not built.

- Platform connections, validation, secrets, lifetimes, input and rendering stay in Rust; composition, appearance and policy stay in Lua.
- Test first, one seam and one test at a time. Before writing any test, list the seams and get the user's agreement, or take them from your brief as a delegate. Likely seams: instance reconciliation, the retained-scene transaction, a capability controller, the wire types in `shared`.
- Name tests by the contract (`atomic_reload_keeps_prior_scene_when_any_surface_fails`). Expected values come from the spec, an ADR or a worked example, never recomputed the way the code does.
- Mock only at system seams (compositor, D-Bus, sysfs, time, processes). Pass environment values in (`config_dir_from` in `shared/src/paths.rs`): `set_var` races every concurrent `getenv`.
- `cargo check` while working, focused `cargo test`, then the checks in `docs/development/checks.md` for the changed paths. As a delegate, follow `docs/development/delegating.md` (Delegate checks).
- Crossing a Wayland or capability seam: verify on the live session (feedback loop 3 in `docs/development/diagnosing.md`).
- Review with [../mantle-review/SKILL.md](../mantle-review/SKILL.md). Commit only when asked.
