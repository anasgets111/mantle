---
name: architecture-review
description: "Find shallow Mantle modules in frequently changed code, confirm each candidate and report deepening targets. Also the design vocabulary: module, interface, seam, adapter, depth. Use when the user says architecture review, deepen, shallow modules, refactor targets, design smell or what should we refactor."
---

# Architecture review

Find architectural friction in code that changes often and propose deepening it: a smaller interface over more implementation. Optimize for testability and locality.

Use the terms in [reference/GLOSSARY.md](reference/GLOSSARY.md): module, interface, depth, seam, adapter, leverage, locality. Never component, service, unit, API, boundary or wrapper. Domain terms come from `CONTEXT.md`. Respect `DECISIONS.md`.

## 1. Explore

Stable code is not worth deepening.

1. Find source hotspots in the target area: `git log --format= --name-only | grep -E '\.(rs|lua)$' | grep -v '^lua-meta/' | sort | uniq -c | sort -rn | head`.
2. Read `CONTEXT.md` and the ADRs for each hotspot (`grep -nE '^## [0-9]{4}\.' DECISIONS.md`).
3. Spawn a fresh read-only sub-agent to audit the hotspots for:
   - shallow modules, where the interface is about as complex as the implementation
   - leaks, such as backend types in Lua payloads or config-specific names in engine code
   - pure functions extracted for tests while the bugs live in their untested callers
4. Apply the deletion test. If deleting a module makes its complexity vanish, it is a pass-through: target it. If the complexity reappears across its callers, the module earns its keep.

## 2. Confirm every candidate

A claim read off the source is weaker than one proven by a failing test. The report says which kind each claim is.

- If a claim is provable, prove it. Write a throwaway test, build with the changed feature, or count with a script instead of a naive grep. Then revert the probe and confirm `git status` is clean.
- A number the first pass got wrong stays visible as a correction.
- Mark a claim `Read only` when nothing was run.

## 3. Report

Render the report with `html_preview` then `html_render` when the host has them. Otherwise write one self-contained HTML file in `/tmp` (hand-written CSS, Mermaid from a CDN, no framework or build step) and open it with `xdg-open`. Never write it into the repo. Layout and rules: [reference/REPORT.md](reference/REPORT.md).

Each candidate gives its files, problem, solution, benefits, strength (`Strong`, `Worth exploring`, `Speculative`), a before and after diagram, and how the claim was confirmed. Show a candidate that conflicts with an ADR only when the friction justifies reopening that ADR, and mark the conflict.

Propose no interfaces yet. End with: "Which of these do we explore?"

## 4. Grill the chosen candidate

Run `grill-me` on the candidate the user picks. While grilling:

- A missing domain term goes into `CONTEXT.md` at once.
- If the user rejects a candidate for a lasting reason, offer to record it in `DECISIONS.md` so it is not proposed again.
- To deepen the module, follow [reference/DEEPENING.md](reference/DEEPENING.md).
- To compare interfaces, run [reference/DESIGN-IT-TWICE.md](reference/DESIGN-IT-TWICE.md).
