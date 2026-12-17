# Mantle

Rust engine that runs desktop shells declared in Lua. It ships no shell; `share/starter/shell.lua` is a
minimal config. Engine code, tests and comments never cite or depend on a user config, and a feature
missing from one is not an engine gap. Tests use self-contained fixtures.
Mechanism and state live in Rust so any config can use them; taste and policy live in Lua. Rust
hard-codes policy only for a privacy or security invariant every config must get, and says so.

Code is the source of truth. Docs follow it: where a doc disagrees, fix the doc. ADRs are history,
cited only as the why behind behavior the code confirms.

## Map

| Path | Holds |
| --- | --- |
| `supervisor/` | `mantle` binary: CLI, capabilities, generations, stub generator |
| `renderer/` | `mantle-renderer`: Wayland, Lua VM, layout, paint, text |
| `shared/` | Wire types, capability payloads and actions, paths, log macros |
| `lua-meta/` | LuaLS stubs for config authors (generated) |
| `demo/director/` | Demo shell that records the README video. Guide: `docs/development/demo.md` |
| `share/starter/` | Minimal `shell.lua`, embedded in the engine; used by `just run` and `just types` |
| `packaging/` | Package definitions, PAM stack, pacman polkit rule |
| `tools/` | Lua formatter, mdBook preprocessor, `heavy-shell/` benchmark config |
| `.githooks/` | `pre-commit`, installed by `just hooks` |
| `.github/workflows/` | `docs.yml` publishes the book; `release.yml` builds packages |
| `docs/` | mdBook site at anasgets111.github.io/mantle. Writing rules and fence tags: `docs/development/documenting.md` |
| `DECISIONS.md` | ADRs, numbered `## 0081.`, cited as ADR-0081. 500+ KB: read one by number (`grep -n '^## 0081\.'`), never the whole file |
| `CONTEXT.md` | Engine vocabulary, no implementation. User-facing terms: `docs/glossary.md` |

## Commands

| Command | Use |
| --- | --- |
| `just` / `just check` | Full suite. The commit hook runs the part the staged paths need |
| `just book` | Build the docs and check local links and anchors. `just docs` serves them |
| `just shots` | Rewrite stale docs screenshots and delete orphaned images, unrelated ones included. Review every changed image |
| `just run [config]` | Build both binaries and run `config` (default `share/starter`). `cargo run -p supervisor` can launch a stale renderer |
| `just swap [args]` | Replace the installed binaries and restart the user's shell. Ask first; read `docs/development/live.md` |
| `just demo`, `preview`, `demo-check` | Read `docs/development/demo.md` first. Recording and previews stop every running shell |
| `just heaptrack` | Read `docs/development/performance.md` first. It replaces the running shell |
| `just tag-release X.Y.Z` | Read `docs/development/release.md` first. Pushing the tag publishes the release |

`just --list` shows every other recipe.

## Checks

- Before checking or committing a change, read `docs/development/checks.md` and run every row that matches.
- Always run `git diff --check` (`git diff --cached --check` for staged edits). Prose alone never needs the full suite.
- The commit hook is the gate for staged Rust, docs and Lua; it skips `just book`, `demo-check` and `mantle -c DIR check`, so run those by hand.
- Delegate branches commit without the hook; they follow `docs/development/delegating.md`.
- Report failed or unavailable checks.

## Ponytail mode

Follow the `ponytail` skill: the smallest complete change, root cause over symptom, deletion over
addition. Mantle adds:

- **Scope.** The change's reach includes generated files, docs and the changelog, and configs that
  stop working. Never cut data integrity.
- **Ceilings.** Mark a deliberate limit with a `ponytail:` comment naming its ceiling and upgrade
  path.
- **Tests.** Cover changed behavior with a runnable check, extending an existing test where possible.
  Choose coverage by risk, not line count. Prose and mechanical edits need none.
- **Domains.** One domain per file; split out a clear second one at any size, like `check`,
  `install` and `aur` in `updates/pacman/`. Past ~700 production lines, review the boundaries.
- **Reports.** When the host offers an HTML preview, present reports, designs and comparisons as a
  rendered page, with diagrams and tables.
- **Prose.** Apply `unslop` to all prose here: docs, comments, changelog, commits and issues.
- **Comments** explain non-obvious decisions or constraints, never narrate code.
- **ADRs.** Append one to `DECISIONS.md` (next number, about 10 lines) only when it passes the bar
  in `.agents/skills/domain-modeling/ADR-FORMAT.md`. Routine choices need none.
- **Changelog.** Every user-facing Lua API or CLI change adds one typed entry under `## Unreleased`
  in `docs/changelog.md`, in the same commit. Format: `docs/development/release.md`.
- **Perf.** A performance change needs an A/B against `main` on real hardware, not only headless;
  settled memory must not grow. Method: `docs/development/performance.md`.
- **Opt-in effects.** A `desktop` shader input or a melt may cost CPU, memory and GPU. Never cap or
  degrade one to save it; it must cost nothing while unused.
- **One spelling.** A general Lua form replaces the old special case, typed `Breaking`. Never keep
  both.
- **Deps.** Never pin a crate below its latest compatible version to remove a duplicate. Update to
  the releases that unify it, or ask.
- **Supervisor.** No service file and no external restart. Durability is panic containment inside
  the running Supervisor; Renderer respawn stays.
- **Publishing.** Pushing (branches or tags) and `just swap` are always the user's explicit call.
- **Attribution.** No `Co-Authored-By:` or other agent trailers in commits or PR bodies.
- **Deferred work** becomes a labeled GitHub issue on this repo, so it survives the session. Before
  filing or labeling, read `docs/development/issues.md`.

## Generated files

Never hand-edit generated output (`lua-meta/`, `docs/capabilities/`, property tables in
`docs/{nodes,surfaces}/` and `docs/guide/paint.md`): change its source, run `just stubs`, commit
both. Never check in Cargo `OUT_DIR` output. Before changing a generated file or its source, read
`docs/development/generated.md` for the source map.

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

Any agent may coordinate others. The coordinator owns the result: it reviews, lands commits on
`main`, and writes `DECISIONS.md` and `docs/roadmap.md`. Before assigning, accepting or landing
delegated work, read `docs/development/delegating.md`.

- One task per git worktree on its own `wt/<name>` branch. Delegates never stash: the stash is
  shared across worktrees. Research runs read-only.
- Each worktree gets its own Cargo target dir on real disk. Never delete `target/debug` while
  something builds in it.
- Run every commit and build, bare cargo included, through `git config mantle.buildWrapper` (one
  machine-wide lock) with `CARGO_BUILD_JOBS=8`: full-core builds have frozen the machine.
- Wait on a pid with a `timeout`, never a `pgrep -f`, `pkill -f` or output-marker loop.
- Delegate commits skip the hook, so even a single branch lands only after `just check` passes on
  the landing tip.

## Live desktop

The running shell is the user's desktop, and the user is often using it.

- Ask the user before forcing anything on the live session: a swap, a restart, input, a recording,
  test windows. Before any of them, read `docs/development/live.md`.
- Never start or restart the shell straight from an agent shell; it dies with the agent's scope.
- Test windows never take focus.
- Take an unlock password through the host's secret prompt, never chat; type harmless text first to confirm focus; relock and turn the display
  off when done. Never test suspend remotely.

## Skills

This file owns repository rules; `docs/development/` holds the procedures; skills own task
workflows. They live in `.agents/skills/` (symlinked as `.claude/skills`): `implement`, `tdd`,
`mantle-review`, `domain-modeling` (ADRs, `CONTEXT.md`), `grill-with-docs` and
`architecture-review`. To diagnose a bug, read `docs/development/diagnosing.md`.
`ponytail`, `unslop`, `grill-me` and `diagnose` are the maintainer's global skills, published in
[anasgets111/dotfiles](https://github.com/anasgets111/dotfiles/tree/main/skills/.agents/skills).
