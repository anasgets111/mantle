---
name: domain-modeling
description: Build and sharpen Mantle's domain model. Use when discussing Mantle terminology, writing or editing CONTEXT.md, recording or editing an ADR in DECISIONS.md, or when the user says grill with docs or wants a Mantle design stress-tested and written down.
---

# Domain modeling

Challenge terms while designing, test them against edge cases, and record settled language and decisions at once. Reading `CONTEXT.md` is not enough; use this skill when the model changes.

## Where terms live

| File | Holds |
| :--- | :--- |
| `CONTEXT.md` | Engine-internal terms and engine notes on glossary terms. Format: [CONTEXT-FORMAT.md](CONTEXT-FORMAT.md) |
| `docs/glossary.md` | Terms a config author meets |
| `DECISIONS.md` | ADRs, `ADR-NNNN`. Bar and format: [ADR-FORMAT.md](ADR-FORMAT.md) |
| `docs/roadmap.md` | What is not built |

## During the session

- Conflict with the glossary: say so at once. "`CONTEXT.md` defines 'Surface instance' as one mapped copy keyed `{id}@{output}`, but you used 'surface' for both the declaration and each output's copy. Which one do you mean?"
- Fuzzy word: propose the precise term. "By 'reload', do you mean the Watcher sending `Reevaluate`, the `Loader` evaluating `shell.lua`, or the retained-scene transaction applying the result?"
- Relationships: probe them with invented edge-case scenarios until the user is precise about where one concept ends.
- Claims about behavior: check the code. "The plan keeps the first MPRIS adapter renderer-local, but the code puts ownership in the supervisor. Which is the intended owner?"
- A settled term goes into `CONTEXT.md` right then, not in a batch. `CONTEXT.md` is not a spec, a scratch pad or a home for implementation decisions, and a config module name is not a term.
- Grilling a plan: follow `grill-me` too, and test the design against the ownership in `docs/capabilities/` (each page's Backend section), the ADRs for the area and the layer split (a need of one config alone belongs in Lua).
- Offer an ADR only when the choice passes the bar in [ADR-FORMAT.md](ADR-FORMAT.md).
