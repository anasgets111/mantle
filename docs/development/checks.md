# Checks

Which checks a change needs, what the commit hook already runs, and how delegate branches differ.

## Checks by change

Run the rows that match the change; combine rows across categories. Always run `git diff --check`
(and `git diff --cached --check` for staged edits). Prose alone never needs the full suite.

| Changed | Checks |
| --- | --- |
| Prose outside `docs/` (README, AGENTS) | Review wording; verify changed links, paths and commands |
| Book prose, links, navigation, theme | `just book` |
| Lua examples, screenshot fixtures, images in `docs/` | `just book` and `cargo test -p renderer every_lua_block_in_the_docs` |
| `demo/director` edits | `just lua demo-check` |
| Lua configs | `just lua types` (needs `lua-language-server`). Types covers only the starter, `demo/director` and stubs; check other runnable configs with `mantle -c DIR check` |
| Rust, Cargo files, compiled fixtures, embedded files | The commit hook; `just check` only when not committing |
| Generated files or their sources | `just stubs`, then the checks for the changed sources and outputs |
| Build tools, hooks, packaging, CI | Validate the changed script, recipe or workflow; run the affected checks |

## Recipes

| Command | Use |
| --- | --- |
| `just` / `just check` | Full suite: fmt-check, test, lint, rustdoc, lua, types. The commit hook runs the part the staged paths need |
| `just fmt` | Format Rust and Lua |
| `just hooks` | Install pre-commit checks chosen by staged paths; stale generated files are rewritten and the commit refused |

`just --list` shows every recipe with its docstring.

## The commit hook

With staged and unstaged edits both present, `just check` sets tracked unstaged edits aside
(untracked files stay). To check the working tree, run `just fmt-check test lint rustdoc lua types`.

The commit is the gate: the hook (`just hooks`) runs, on the staged tree, the stub goldens plus
fmt-check, test, lint and rustdoc for Rust paths, the docs-example test for docs, and `lua types`
for Lua. Don't run those before committing; on failure, fix and recommit.

The hook skips `just book`, `demo-check` and `mantle -c DIR check`: run those by hand. Report
failed or unavailable checks.

Delegate branches are the exception: they commit without the hook, and the landing's `just check`
gates them. Their checks are in [Delegating](delegating.md).

## Tests

- Tests live beside the code in `#[cfg(test)] mod tests`; `shared/tests` is the only exception.
- Docs Lua blocks run per their fence tags; `lua,shot` blocks must match their images in
  `docs/images/`. Rules: [Documenting](documenting.md).
