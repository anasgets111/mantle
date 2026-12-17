---
name: grill-with-docs
description: Grill a Mantle plan against CONTEXT.md, the capability docs and the ADRs, recording terms and decisions as they settle. Use when the user says grill with docs, grill this against the docs, record an ADR, or wants a Mantle design stress-tested and written down.
---

# Grill with docs

Read and follow both:

- `grill-me`, at `~/.agents/skills/grill-me/SKILL.md`
- [../domain-modeling/SKILL.md](../domain-modeling/SKILL.md)

Then:

- Use the exact terms in `CONTEXT.md`.
- Test the design against the ownership in `docs/capabilities/` (each page's Backend section) and the ADRs for the area.
- Test it against the layer split: the framework stays generic, and a need of one config alone belongs in Lua.
- Update `CONTEXT.md` when a term changes. Write an ADR only when it passes the bar in [../domain-modeling/ADR-FORMAT.md](../domain-modeling/ADR-FORMAT.md).
- Stop after each round and wait for the user's answer.
