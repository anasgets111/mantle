# Design it twice

The first interface is usually wrong. For a deepening candidate, get three different designs from parallel sub-agents, then pick one. Terms: [GLOSSARY.md](GLOSSARY.md).

## 1. Frame the problem

Show the user, then continue without waiting:

- Constraints: what the interface must achieve.
- Dependencies, by kind from [DEEPENING.md](DEEPENING.md).
- A rough Rust (or Lua caller) sketch of the constraints. A baseline, not a proposal.

## 2. Spawn three sub-agents

Spawn three fresh sub-agents in parallel, no more. Give each the code, `CONTEXT.md` and [GLOSSARY.md](GLOSSARY.md), and one directive:

1. Minimal: one to three entry points, everything else hidden.
2. Extensible: several use cases and later extensions, such as a trait with several implementors.
3. Common caller: the default case is a one-liner in Rust or Lua.

Each returns:

1. Interface: Rust signatures, the Lua call if exposed, error modes, invariants.
2. Usage: one or two caller lines.
3. What the seam hides.
4. Adapters for tests and production.
5. Trade-offs: where leverage is high and where it drops.

## 3. Compare and recommend

Present the designs one after another, not as a menu. Compare depth, locality and seam placement. Then recommend one design, or a hybrid if parts combine well.
