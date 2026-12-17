# Delegating to agents

Any agent may coordinate others. The coordinator owns the result: it reviews, lands commits on
`main`, and writes `DECISIONS.md` and `docs/roadmap.md`.

## Assigning

- **Brief.** A delegate starts cold and cannot ask. Give it the files, the decisions already made,
  what must not change, the exact checks, an insertion ceiling, and permission to push back with
  evidence.
- **Isolation.** One task per git worktree, on its own branch `wt/<name>` cut from `main`.
  A delegate commits only there, one commit per change (`--amend` for follow-ups), and never
  stashes: the stash is shared across worktrees. Research runs read-only.
- **Shared outputs.** Delegates run `just stubs` and commit the regenerated files with their change.
  On a rebase conflict in a generated file, take either side, then `just stubs`; resolve
  changelog conflicts by hand.

## Building

- **Build.** Cargo names workspace artifacts by path relative to the workspace root, so worktrees
  sharing one `CARGO_TARGET_DIR` overwrite each other's crates and test stale code. Give each its
  own target dir. A target that was shared keeps foreign artifacts cargo thinks are fresh:
  `cargo clean -p shared -p supervisor -p renderer` before trusting it again. Keep target dirs on
  real disk, never `/tmp` (tmpfs). `target/swap` is disposable; before `just swap`, run
  `cargo sweep --time 2`. Never delete `target/debug` while something builds in it.
- **Lock.** A commit is a full build: commits and builds take one machine-wide lock, so only one
  runs at a time. The hook and the justfile's build recipes take it when
  `git config mantle.buildWrapper` names the lock command (shared by every worktree). Run bare
  cargo commands through it too (`TIMEOUT=1800 "$(git config mantle.buildWrapper)" cargo …`), with
  `CARGO_BUILD_JOBS=8`: full-core builds have frozen the machine.
- **Wait.** Record each delegate's process id and arm a notification that fires on exit, so nothing
  finished sits unread. Every blocking command carries a `timeout`, and tests run in the
  foreground. No `pgrep -f`, `pkill -f` or output-marker wait loops: they match their own command
  line or wait forever. Wait on a pid. A delegate kills its background processes and commits
  before handing back; check for its leftover loops afterwards. A cancelled delegate can still
  hold the build lock: kill its cargo processes by pid.

## Delegate checks

A delegate iterates on the tests it touched (`cargo test -p <crate> <filter>`), runs the rows the
hook skips ([Checks](checks.md)), `just fmt`, `cargo clippy -p <crate> --all-targets` and
`just stubs` when a generated file's source changed, then commits with `--no-verify`: the hook's
full suite runs once per landing instead of on every amend. Never the full `just check`.

After committing, it runs `cargo mutants --in-place --in-diff <(git diff main...) -p <crate>`
under the lock, and kills each missed mutant with a test or names why it can't.

## Accepting

- **Distrust.** A delegate's report is a claim. Check its decisions item by item against the diff,
  then have three fresh read-only agents with no stake audit it, one lens each: decisions and
  bugs; size and duplication; tests, lifecycle, security and docs. Slop shows as a diff over its
  ceiling, helpers that duplicate existing code, a feature quietly narrowed, or tests that assert
  nothing new. Grep for an existing equivalent of every new function, type and fixture. Audit the
  commit (`git show wt/<name>`), so new files are included.
- **Plausibility bar.** A finding blocks only if a plausible config reaches it: ordinary sizes,
  border widths under half the box, lengths of at least 0.1 px. Reviewers list anything rarer
  apart, and it never goes back to the delegate. Once a branch's findings are all below the bar,
  stop the fix rounds and land it, naming the leftovers in a `ponytail:` comment.
- **Sandbox.** A delegate's sandbox may block sockets, D-Bus and Wayland. Rerun failures it reports
  outside the sandbox before believing them.

## Landing

Send real gaps back to the same delegate, which keeps its context and amends on its own base; the
coordinator fixes small findings (a trailer, a rewrap, a few lines) itself.

Land approved branches as a stack: in one landing worktree on `main`, cherry-pick each branch's
commits, run `just check` once on the tip, then fast-forward `main`. Delegate commits never ran the
hook, so a single branch lands the same way. A failure there is fixed and the stack rechecked; a
cherry-pick conflict goes back to that branch's delegate. Then remove each worktree, branch and
target dir.
