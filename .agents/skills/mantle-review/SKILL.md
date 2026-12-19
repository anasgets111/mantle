---
name: mantle-review
description: Review a Mantle diff on three separate axes (standards, spec, correctness) with three fresh sub-agents. Use when the user says review it, review the diff, review the branch, review the delegate's work or review before merge, in Mantle.
---

# Mantle review

Review the diff between `HEAD` and a fixed point on three independent axes:

1. Standards: does it follow `AGENTS.md` and the smells below?
2. Spec: does it build exactly what was asked, with no scope creep?
3. Correctness: assume the diff is wrong and find how.

Run the three axes in parallel, each in its own fresh sub-agent, never a fork of the implementing session. A fork inherits the implementer's reasoning, and the correctness reviewer must see the diff and nothing else.

## 1. Pin the target

- Ask for the fixed point (`main`, `HEAD~5`, a SHA) if not given.
- Check it with `git rev-parse` and stop if the diff is empty.
- Diff: `git diff <fixed-point>...HEAD`. Commits: `git log <fixed-point>..HEAD --oneline`.

## 2. Find the spec

In order: issue references in the commits (`#123`, `Closes #45`), a path the user gives, then `docs/` and the ADRs the commits cite. If none exists, ask. With no spec, the spec reviewer reports "No spec available" and stops.

## 3. Standards

`AGENTS.md` overrides the smells below. Skip what `just check` enforces: rustfmt, clippy, luafmt, rustdoc links.

| Smell | Meaning | Fix |
| :--- | :--- | :--- |
| Avoidable lines | Code the change does not need, or dead code it leaves behind | Delete it |
| Framework leak | Rust code, a test or a comment that depends on a particular config | Inline fixture; state the engine reason |
| Speculative generality | Traits, hooks or options for future needs | Delete; inline until a real need exists |
| Middle man | A function or module that only delegates | Delete; call the target |

Also flag the usual smells: unclear names, duplicated code, feature envy, primitive obsession, repeated switches. Data clumps: the same 3 or 4 parameters travel together (extract a struct). Shotgun surgery: one change edits about 10 files (consolidate into one module). Divergent change: one file changes for 5 unrelated reasons (split it).

## 4. Spawn three sub-agents

Each returns findings only, each with its location, without restating the diff.

- Standards. Input: diff, commits, `AGENTS.md`, the smells above. Separate hard repo violations from judgment calls.
- Spec. Input: diff, commits, the spec and the brief's `Cuts:` line. Flag missing requirements, wrong behavior and scope creep. Quote the spec. A part of the spec left undone is a blocker unless `Cuts:` quotes the user approving it; never "land with partial scope".
- Correctness. Input: the raw diff only. No commits, spec, standards or summary of intent. Hunt for lifetime and memory bugs (use-after-free, dangling pointers handed to FFI or callbacks, double free), concurrency bugs (races, deadlocks, a lock dropped before its critical section ends), logic errors, and unhandled edges (empty input, zero, negative, the last loop iteration, an untested error path). Each finding gets `CONFIRMED` (failing execution traced) or `PLAUSIBLE` (suspicious, not fully traced) and a concrete failure scenario.

## 5. Report

Print the three reports verbatim under `## Standards`, `## Spec` and `## Correctness`. Do not merge them: a diff can meet the spec and still break standards, or pass standards and still use a freed pointer.

End with one line: the finding count per axis and the worst blocker in each.
