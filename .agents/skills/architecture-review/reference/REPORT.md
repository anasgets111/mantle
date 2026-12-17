# Report layout

Render with `html_preview` then `html_render` when the host has them; otherwise write one self-contained HTML file in `/tmp` (hand-written CSS, Mermaid from a CDN, no framework or build step) and `xdg-open` it. Never write the report into the repo.

## Order

1. Confirmation table, first: one row per candidate with its ID, how it was checked (`Confirmed by test`, `Corrected`, `Read only`) and what the check showed. Below it, the probes that touched the tree and that `git status` is clean.
2. Corrections table, on a re-review only: each changed number, what was said before, what was confirmed, and why the first answer was wrong. Withdrawn claims count too: an objection dropped on reasoning stays open until it has a measured number.
3. Four numbers that carry the argument. Real counts.
4. One card per candidate: title, strength (`Strong`, `Worth exploring`, `Speculative`), kind (Deepening, Dependency, Seam), files, one-sentence problem, one-sentence solution, the check's output, one diagram, benefits of six words or fewer, and any ADR conflict.
5. Top recommendation: the target, and the reason in one sentence tied to a number already in the report. If the user asked a direct question, answer it here in two sentences.

## Diagrams

Pick one per point:

- Shallow module: a tall interface box over a thin implementation box, before and after.
- Call flow or a leak across a seam: a Mermaid `flowchart` pair, before and after. Draw a seam as `-.seam.->` and mark the leaking nodes with one `leak` class.

## Prose

Follow `unslop`. Numbers instead of adjectives ("33 call sites"). Terms from [GLOSSARY.md](GLOSSARY.md). No closing summary; the top recommendation is the ending.
