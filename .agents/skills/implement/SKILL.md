---
name: implement
description: Build one planned Mantle slice against the docs and ADRs, test-first at agreed seams, then review. Use when the user says implement <slice> or implement this. Run only when the user asks.
disable-model-invocation: true
---

# Implement

Build the slice against the user docs in `docs/` (start at `docs/introduction.md`), the relevant `DECISIONS.md` entries and the `CONTEXT.md` terms. `docs/roadmap.md` lists what is not built.

- Framework first. Platform connections, validation, secrets, lifetimes, input and rendering stay in Rust; composition, appearance and policy stay in Lua. No Rust code depends on a particular config.
- Smallest diff. Delete what the change makes redundant.
- Test at agreed seams: read [../tdd/SKILL.md](../tdd/SKILL.md).
- `cargo check` while working, focused `cargo test`, then the `AGENTS.md` checks for the changed paths. As a delegate, run only the rows the commit hook skips; never `just check`.
- Crossing a Wayland or capability seam: verify on the live session (step 1 of [../diagnosing-bugs/SKILL.md](../diagnosing-bugs/SKILL.md)).
- Review with [../mantle-review/SKILL.md](../mantle-review/SKILL.md). Commit only when asked.
