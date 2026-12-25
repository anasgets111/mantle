# Delegating to agents

Any agent may coordinate others. The coordinator owns the result: it reviews, lands commits on
`main`, and writes `DECISIONS.md` and `docs/roadmap.md`.

## Assigning

- **Brief.** A delegate starts cold and cannot ask. Give it the files, the decisions already made,
  what must not change, the exact checks, an insertion ceiling, and permission to push back with
  evidence. Scope is the whole issue: the brief has a line `Cuts: none`, or quotes the user
  approving each part left out. A research delegate's "defer this" is a question for the user, not
  a cut.
- **Isolation.** Each parallel delegate gets its own git worktree on a branch `wt/<name>` cut from
  `main`; serial work stays in the main checkout. Claude Code's worktree hook names the branch;
  rename any other (`git branch -m wt/<name>`) first. A delegate commits only there, one commit
  per change (`--amend` for follow-ups), and never stashes: the stash is shared across worktrees.
  Research runs read-only, with no worktree, unless it builds a prototype.
- **Shared outputs.** Delegates run `just stubs` and commit the regenerated files with their change.
  On a rebase conflict in a generated file, take either side, then `just stubs`; resolve
  changelog conflicts by hand.

## Big features

A big feature adds a new Lua API, touches privacy or security, or behaves differently per compositor.
It takes three steps, and the user approves the design before the last one:

1. **Research.** Read how the compositors, protocols and other shells do it. Name the configs that
   need it and what they can already do without it. "Don't build it" is a valid result.
2. **Prototype.** Build the smallest version that tests the riskiest assumption, in a worktree. Never
   land it: save it as an untracked patch.
3. **Build.** Show the user the API options with a Lua example each, the evidence, the risks and the
   open questions. Write the final version from the design they approve, not by polishing the prototype.

Mark each claim in the report as read in source, measured or assumed. Bug fixes and small additions to
an existing API skip these steps.

## Building

- **Build.** Give each worktree its own target dir; a shared one tests stale code. A target that was shared keeps foreign artifacts cargo thinks are fresh:
  `cargo clean -p shared -p supervisor -p renderer` before trusting it again. Keep target dirs on
  real disk, never `/tmp` (tmpfs). Never delete `target/debug` while something builds in it.
- **Lock.** A commit is a full build: commits and builds take one machine-wide lock, so only one
  runs at a time. The hook and the justfile's build recipes take it when
  `git config mantle.buildWrapper` names the lock command (shared by every worktree). Run bare
  cargo commands through it too (`TIMEOUT=1800 "$(git config mantle.buildWrapper)" cargo …`).
  `.cargo/config.toml` caps builds at 8 jobs: full-core builds have frozen the machine.
- **Wait.** Record each delegate's process id and arm a notification that fires on exit, so nothing
  finished sits unread. Every blocking command carries a `timeout`, and tests run in the
  foreground. Wait as `AGENTS.md` says. A delegate kills its background processes and commits
  before handing back; check for its leftover loops afterwards. A cancelled delegate can still
  hold the build lock: kill its cargo processes by pid.

## Delegate checks

A delegate iterates on the tests it touched (`cargo test -p <crate> <filter>`; `renderer` and
`supervisor` are bin-only, so no `--lib`), runs the rows the hook skips ([Checks](checks.md)),
`just fmt`, `cargo clippy -p <crate> --all-targets` and `just stubs` when a generated file's
source changed, then commits with `--no-verify`: the hook's full suite runs once per landing
instead of on every amend. Never the full `just check`. The commit message ends `Fixes #N`, or
`Refs #N` when the issue stays open.

After committing, it runs `just mutants <crate>` and kills each missed mutant with a test or names
why it can't. Its report pastes each new test's failure on `main`: a test with no red run is a
claim. A refactor with no behavior change skips mutants: the compiler and the existing tests cover
moved code. Run mutants once, on the branch's final commit: not after a small review amend, and not
for docs- or test-only commits. A missed mutant in code the branch didn't change belongs to `main`.

## Accepting

- **Distrust.** A delegate's report is a claim. Check its decisions item by item against the diff,
  then review `wt/<name>` with the `mantle-review` skill. Slop shows as a diff over its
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

Rebase the branch on `main`, then run `just land wt/<name>`. It runs `just check book` in the branch's
worktree, fast-forwards `main`, moves untracked notes to `.git/landed/` and removes the worktree and
branch. Its last line lists the issues a push will close: add a missing `Fixes #N` before pushing.

Land several as a stack: cherry-pick each branch's commits into one landing worktree on `main`, then
`just land wt/land wt/<name>...` checks once and clears them. It keeps a branch whose patch changed on
the way: compare it with `main`, then remove it by hand. A failure is fixed and the stack rechecked; a
cherry-pick conflict goes back to that branch's delegate. Remove target dirs outside the worktree.
