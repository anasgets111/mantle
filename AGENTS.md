# Mantle

Rust engine that runs desktop shells declared in Lua. It ships no shell; `share/starter/shell.lua` is a
minimal config. Engine code, tests and comments never cite or depend on a user config, and a feature
missing from one is not an engine gap. Tests use self-contained fixtures.
Mechanism and state live in Rust so any config can use them; taste and policy live in Lua. Rust
hard-codes policy only for a privacy or security invariant every config must get, and says so.
Policy is what users would reasonably want different. A fix nobody would turn off is not policy: it
belongs in Rust, on by default, with no option.

Code is the source of truth. Docs follow it: where a doc disagrees, fix the doc. ADRs are history,
cited only as the why behind behavior the code confirms.

## Map

| Path | Holds |
| --- | --- |
| `supervisor/` | `mantle` binary: CLI, capabilities, generations, stub generator |
| `renderer/` | `mantle-renderer`: Wayland, Lua VM, layout, paint, text |
| `shared/` | Wire types, capability payloads and actions, paths, log macros |
| `lua-meta/` | LuaLS stubs for config authors (generated) |
| `share/starter/` | Minimal `shell.lua`, embedded in the engine; used by `just run` and `just types` |
| `packaging/` | Package definitions, PAM stack, pacman polkit rules |
| `tools/` | Lua formatter, mdBook preprocessor, architecture map (`archmap.*`), `heavy-shell/` benchmark config |
| `.githooks/` | `pre-commit`, installed by `just hooks` |
| `.github/workflows/` | `docs.yml` publishes the book; `release.yml` builds packages |
| `docs/` | mdBook source. Writing rules and fence tags: `docs/development/documenting.md` |
| `DECISIONS.md` | ADRs, numbered `## 0081.`, cited as ADR-0081. 500+ KB: read one by number (`grep -n '^## 0081\.'`), never the whole file |
| `CONTEXT.md` | Engine vocabulary, no implementation. User-facing terms: `docs/glossary.md` |

## Commands

| Command | Use |
| --- | --- |
| `just` / `just check` | Full suite. The commit hook runs the part the staged paths need |
| `just book` | Build the docs and check local links and anchors. `just docs` serves them |
| `just shots` | Rewrite stale docs screenshots and delete orphaned images, unrelated ones included. Review every changed image |
| `just run [config]` | Build both binaries and run `config` (default `share/starter`). `cargo run -p supervisor` can launch a stale renderer |
| `just land BRANCH` | Check a rebased `wt/` branch, fast-forward `main`, remove its worktree. Never pushes |
| `just swap [args]` | Replace the installed binaries and restart the user's shell. Ask first; read `docs/development/live.md` |
| `just heaptrack` | Read `docs/development/performance.md` first. It replaces the running shell |
| `just tag-release X.Y.Z` | Read `docs/development/release.md` first. Pushing the tag publishes the release |

## Checks

- Before checking or committing a change, read `docs/development/checks.md` and run every row that matches.

## Ponytail mode

On top of the `ponytail` skill, Mantle adds:

- **Scope.** The change's reach includes generated files, docs and the changelog, and configs that
  stop working. Never cut data integrity.
- **Tests.** Cover changed behavior with a runnable check, extending an existing test where possible.
  Choose coverage by risk, not line count. Prose and mechanical edits need none.
- **Domains.** One domain per file; split out a clear second one at any size, like `check`,
  `install` and `aur` in `updates/pacman/`. Past ~700 production lines, review the boundaries.
- **ADRs.** Append one to `DECISIONS.md` (next number, about 10 lines) only when it passes the bar
  in `.agents/skills/domain-modeling/ADR-FORMAT.md`. Routine choices need none.
- **Changelog.** Every user-facing Lua API or CLI change adds one typed entry under `## Unreleased`
  in `docs/changelog.md`, in the same commit. Format: `docs/development/release.md`.
- **Perf.** Performance changes follow `docs/development/performance.md`.
- **Opt-in effects.** A `desktop` shader input or a melt may cost CPU, memory and GPU. Never cap or
  degrade one to save it; it must cost nothing while unused.
- **One spelling.** A general Lua form replaces the old special case, typed `Breaking`. Never keep
  both.
- **Deps.** Never pin a crate below its latest compatible version to remove a duplicate. Update to
  the releases that unify it, or ask.
- **Supervisor.** No service file and no external restart. Nothing contains a panic: release builds
  abort on one, so the Supervisor re-executes itself in place (`supervisor/src/crash.rs`) and starts
  cold, with only the session lock marker carried over. A fatal signal such as SIGSEGV still ends it.
  Renderer respawn stays.
- **Publishing.** Pushing (branches or tags) and `just swap` are always the user's explicit call.
- **Deferred work** becomes a labeled GitHub issue here; first read `docs/development/issues.md`.

## Generated files

Never hand-edit generated output (`lua-meta/`, `docs/capabilities/`, property tables in
`docs/{nodes,surfaces}/` and `docs/guide/paint.md`): before changing one or its source, read
`docs/development/generated.md`.

## Logging

- Use `error!`, `warn!`, `notice!`, `info!`, `debug!` from `shared`, imported by path
  (`use shared::warn;`). The macro adds timestamp, level and subsystem; never repeat the subsystem.
- `notice!`: start, reload, respawn, stop. `info!`: state changes, never setup (ADR-0251).
- `eprintln!` (shared's non-panicking override) only for CLI output before `shared::log::init`.
- `MANTLE_LOG` takes filters like `debug`, `warn,tray=debug`, `network=off` (ADR-0229).

## Testing

- Tests live beside the code in `#[cfg(test)] mod tests`; `shared/tests` is the only exception.
- Never hardcode `/sys` or `/proc`: readers take `sys_root`/`proc_root`; tests pass a tempdir.
- D-Bus tests use `p2p_pair()` from `supervisor/src/capabilities/test_support.rs`, or `private_bus()`
  there when they need `NameOwnerChanged`; never the session or system bus.
- `unwrap()` is a clippy error outside tests (`unwrap_used`); production code uses `let .. else`, `?`,
  or `expect` naming the invariant. Tests wait by polling inside a bound (`within` in `test_support`),
  never by a fixed sleep.

## Delegating to agents

Before assigning, accepting or landing delegated work, or starting a big feature, read
`docs/development/delegating.md`.

- Run every commit and build, bare cargo included, through `git config mantle.buildWrapper`, one
  machine-wide lock. `.cargo/config.toml` caps builds at 8 jobs.
- In T3, run a long build as a tracked background task, call `t3_background_wait` and end the turn.
  Subagents, and agents without that tool, wait on a pid with a `timeout`. Never a `pgrep -f`,
  `pkill -f` or output-marker loop.
- For Claude Code, `tools/agent-hooks.sh` (wired in `.claude/settings.json`) refuses bare cargo,
  `pgrep -f`, `git stash` and in-place mutants, and blocks a subagent from finishing while a build it
  started runs; other agents follow these by hand.

## Live desktop

The running shell is the user's desktop, and the user is often using it.

- Ask the user before forcing anything on the live session: a swap, a restart, input, a recording,
  test windows. Before any of them, read `docs/development/live.md`.
- Never restart the agent app or start the shell straight from an agent shell: each has killed the
  agent itself.
- Never run or suggest `mantle init` for the maintainer's config, even when `mantle check` says the
  stubs differ: their LuaLS reads this checkout's `lua-meta/`, which `just stubs` updates.

## Skills

For ADRs and `CONTEXT.md`, use `domain-modeling`. To diagnose a bug, read
`docs/development/diagnosing.md`.
