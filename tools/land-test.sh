#!/usr/bin/env bash
# land.sh against a scratch repo: every refusal leaves main, worktree and branch untouched.
set -uo pipefail
land=$(realpath "$(dirname "$0")")/land.sh; d=$(mktemp -d); cd "$d" || exit 1
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t GIT_CONFIG_GLOBAL=/dev/null
fails=0; git init -q -b main r; cd r || exit 1
printf 'check:\n    @test ! -e fail\n    @if [ -e regen ]; then echo x >>log; fi\nbook:\n    @echo book\n' >justfile
printf 'target/\n' >.gitignore; echo a >log; git add -A; git commit -qm base
wt() { git worktree add -q -b "wt/$1" "../$1" main; }
c() { (cd "../$1" && echo "$2" >>"${3:-$1}" && git add -A && git commit -qm "$2${4:+

$4}"); }
ok() { if "$land" "$@" >../out 2>&1; then echo "ok    lands: $*"; else echo "FAIL  should land: $*"; cat ../out; fails=1; fi; }
no() { local want=$1 m; shift; m=$(git rev-parse main; git worktree list; git branch)
    if ! "$land" "$@" >../out 2>&1 && grep -q "$want" ../out && [ "$m" = "$(git rev-parse main; git worktree list; git branch)" ]; then echo "ok    refuses: $want"; else echo "FAIL  $want"; cat ../out; fails=1; fi; }
is() { if eval "$2"; then echo "ok    $1"; else echo "FAIL  $1"; fails=1; fi; }

wt issue-1; c issue-1 one one; mkdir ../issue-1/target ../issue-1/.rig; echo big >../issue-1/target/b; echo note >../issue-1/.rig/n.md
no 'no branch' wt/nope
echo edit >>../issue-1/log; no 'uncommitted changes' wt/issue-1; git -C ../issue-1 checkout -q log
echo edit >>log; no 'main has uncommitted' wt/issue-1; git checkout -q log
ok wt/issue-1
is 'main moved, worktree and branch gone' '[ -e one ] && [ ! -e ../issue-1 ] && ! git show-ref -q refs/heads/wt/issue-1'
is 'untracked note saved' '[ "$(cat .git/landed/wt/issue-1/.rig/n.md)" = note ]'

for n in 1 2; do wt again; c again "again $n"; echo "note $n" >../again/n.md; ok wt/again; done
is 'a reused branch name keeps the earlier note' '[ "$(sort -u .git/landed/wt/again/n.md* | tr "\n" ,)" = "note 1,note 2," ] && [ "$(cat .git/landed/wt/again/n.md)" = "note 2" ]'

wt issue-2; c issue-2 two; touch ../issue-2/fail; no 'checks failed' wt/issue-2; rm ../issue-2/fail
touch ../issue-2/regen; no 'uncommitted\|changed while' wt/issue-2; git -C ../issue-2 checkout -q log; rm ../issue-2/regen
wt other; c other other; ok wt/other; no 'behind main' wt/issue-2
git -C ../issue-2 rebase -q main; ok wt/issue-2

pick() { git worktree add -q -b wt/land ../land main; git -C ../land cherry-pick "$@" >/dev/null 2>&1; }
wt issue-3; c issue-3 three; wt issue-4; c issue-4 four; pick wt/issue-3 wt/issue-4
ok wt/land wt/issue-3 wt/issue-4
is 'stack: all three cleared' '[ "$(git worktree list | wc -l)" = 1 ] && [ "$(git branch | wc -l)" = 1 ]'
wt issue-5; c issue-5 five; pick wt/issue-5; echo more >>../issue-5/issue-5; git -C ../issue-5 commit -qa --amend --no-edit
"$land" wt/land wt/issue-5 >../out 2>&1
is 'keeps a branch amended after it was picked' 'grep -q "kept wt/issue-5" ../out && grep -q more ../issue-5/issue-5'

wt a; c a aa; wt b; c b bb; "$land" wt/a wt/b >../out 2>&1
is 'keeps a branch whose commit is not on main' 'grep -q "kept wt/b.* bb" ../out && [ -e ../b/b ]'
cd ..; rm -rf "$d"; [ $fails = 0 ] && echo 'land: all cases pass'; exit $fails
