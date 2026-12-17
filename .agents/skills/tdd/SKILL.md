---
name: tdd
description: Test-first work in Mantle at agreed seams. Use when the user wants a feature or bug fix built test-first, says red-green or TDD, or asks for integration tests.
---

# TDD

Red, then green, one seam and one test per cycle. Green means only enough code to pass that test: no code for future tests, no speculative features. Refactoring belongs to review (`mantle-review`), not the loop.

## Agree the seams first

Before writing any test, list the seams under test and get the user's agreement, or take them from your brief as a delegate. Write no test at an unconfirmed seam.

Likely Mantle seams:

- instance reconciliation
- the retained-scene transaction
- a capability controller
- the wire types in `shared`

If the interface shape itself is in question, use the terms and rules in [../architecture-review/reference/GLOSSARY.md](../architecture-review/reference/GLOSSARY.md).

## Mantle rules

- Tests use inline fixtures, never a user config. Lua fixtures run in a tempdir.
- Name tests by the contract: `atomic_reload_keeps_prior_scene_when_any_surface_fails`.
- Expected values come from the spec, an ADR or a worked example, never recomputed the way the code does.
- Mock only at system seams. Details: [mocking.md](mocking.md). Good and bad examples: [tests.md](tests.md).
- Read `CONTEXT.md` so test names use its terms, and respect the ADRs for the area.
