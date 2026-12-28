#!/usr/bin/env bash
# Lands a checked branch on main and clears it away. `just land BRANCH [MORE...]`, from any worktree.
#
# BRANCH has its own worktree and sits on top of main. It must pass `just check book` there; then main
# fast-forwards to it, and its worktree and branch go. MORE are branches whose commits were
# cherry-picked into BRANCH: they are only cleared. One whose patch is not on main (amended since, or
# picked with a conflict) is kept. Untracked files (research notes, prototype patches) move to
# `.git/landed/BRANCH/` first. Stops at the first problem; safe to run again. Never pushes.
set -euo pipefail
die() { echo "land: $*" >&2; exit 1; }
[ $# -gt 0 ] || die "usage: just land BRANCH [MORE...]"
common=$(git rev-parse --path-format=absolute --git-common-dir)
root=$(dirname "$common")
cd "$root" # The caller may stand in a worktree this removes.
[ "$(git branch --show-current)" = main ] || die "$root is not on main"
[ -z "$(git status --porcelain --untracked-files=no)" ] || die "main has uncommitted changes"

worktree() { git worktree list --porcelain | awk -v b="branch refs/heads/$1" '/^worktree /{w = substr($0, 10)} $0 == b {print w}'; }
for b in "$@"; do
    git show-ref -q --verify "refs/heads/$b" || die "no branch $b"
    w=$(worktree "$b")
    [ "$w" != "$root" ] || die "$b is checked out in the main checkout"
    [ -z "$w" ] || [ -z "$(git -C "$w" status --porcelain --untracked-files=no)" ] || die "$w has uncommitted changes"
done

tip=$1
git merge-base --is-ancestor main "$tip" || die "$tip is behind main; rebase it first"
if [ "$(git rev-parse main)" != "$(git rev-parse "$tip")" ]; then
    w=$(worktree "$tip")
    [ -n "$w" ] || die "$tip has no worktree to check it in"
    sha=$(git rev-parse "$tip")
    log="$common/land.log"
    (cd "$w" && just check book) >"$log" 2>&1 || { tail -30 "$log" >&2; die "checks failed; full log: $log"; }
    [ "$(git rev-parse "$tip")" = "$sha" ] && [ -z "$(git -C "$w" status --porcelain --untracked-files=no)" ] ||
        die "$tip changed while it was checked"
    git merge -q --ff-only "$sha"
fi

for b in "$@"; do
    left=$(git cherry -v main "$b" | grep '^+' || true)
    [ -z "$left" ] || die "kept $b; compare it with main and remove it by hand if it landed: $left"
    w=$(worktree "$b")
    if [ -n "$w" ]; then
        (cd "$w" && git ls-files -z --others --exclude-standard) | while IFS= read -r -d '' f; do
            mkdir -p "$common/landed/$b/$(dirname "$f")"
            # A branch name is reused: the note an earlier landing saved becomes `NAME.~1~`.
            mv --backup=numbered "$w/$f" "$common/landed/$b/$f"
            echo "saved $common/landed/$b/$f"
        done
        git worktree remove "$w"
    fi
    git branch -q -D "$b"
    echo "cleared $b"
done
git log --oneline -1
closes=$(git log --format=%B '@{u}..main' 2>/dev/null | grep -oiE '\b(fixes|closes) #[0-9]+' | grep -o '#.*' | sort -uV | tr '\n' ' ' || true)
echo "a push will close: ${closes:-nothing}"
