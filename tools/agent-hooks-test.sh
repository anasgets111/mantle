#!/usr/bin/env bash
# Cases for agent-hooks.sh's Bash guard: deny what the rules ban, allow the right spelling.
set -u
H="$(dirname "$0")/agent-hooks.sh"
fails=0
t() {
    out=$(jq -n --arg c "$2" '{tool_input: {command: $c}}' | "$H" bash)
    got=allow
    [ -n "$out" ] && got=deny
    [ "$got" = "$1" ] || { echo "FAIL: expected $1, got $got: $2"; fails=$((fails + 1)); }
}
t deny 'pkill -f "cargo test"'
t deny 'pgrep -af mantle'
t deny 'pkill --full checkupdates'
t allow 'pgrep -x mantle'
t deny '/x/cargo.sh cargo test -p renderer --lib -- wayland::'
t deny 'cargo test --lib -p supervisor'
t allow '/x/cargo.sh cargo test -p shared --lib'
t allow '/x/cargo.sh cargo test -p renderer layout::'
t deny 'git stash'
t deny 'git stash push -m x'
t deny 'git stash pop'
t allow 'git stash list'
t allow 'git stash show -p'
t deny '/x/cargo.sh cargo mutants --in-place --in-diff d -p renderer'
t deny 'CARGO_BUILD_JOBS=8 cargo clippy -p supervisor'
t deny 'cd /w && cargo test -p shared'
t allow 'TIMEOUT=1800 "$(git config mantle.buildWrapper)" cargo test -p shared'
t allow 'cargo fmt --all'
t allow 'cargo metadata --format-version 1'
t allow 'just check'
t allow 'git commit -m "fix cargo test flake"'
t allow "echo 'run cargo test later'"
t deny 'pgrep -fa mantle'
t deny 'git stash -u'
t deny 'git -C ../mantle stash push'
t deny 'bash -lc "cargo test -p renderer --lib"'
t deny '/x/cargo.sh cargo test -p renderer && cargo test -p shared'
t deny 'git config mantle.buildWrapper; cargo test -p renderer'
t deny 'cargo doc --workspace --no-deps'
t allow '/x/cargo.sh cargo test -p renderer && /x/cargo.sh cargo test -p shared --lib'
t allow 'git commit -m "Refuses pgrep/pkill -f, bare cargo and git stash"'
t allow $'git commit -F - <<\'EOF\'\nRun cargo test\npkill -f x and git stash\nEOF'
t allow $'git commit -m "$(cat <<\'EOF\'\nSubject\n\ncargo test -p renderer --lib\nEOF\n)"'
t allow $'git commit -m "Subject\n\ncargo test passes"'
t allow 'git commit -m "Run cargo test; cargo clippy passes"'
t allow 'grep -rn "git stash" docs/'
t allow 'rg -n "pgrep -f" docs'
t allow 'git log --grep=stash'
t allow 'git show stash@{0}'
t allow 'git add supervisor/src/stash.rs'
t allow '$(git config mantle.buildWrapper) cargo test -p shared'
t allow 'W=$(git config mantle.buildWrapper); $W cargo test -p shared'
t deny '"$(git config mantle.buildWrapper)" cargo test --package renderer --lib'
t deny $'cat <<EOF > f && cargo test\nbody\nEOF'
t deny "sh -c 'pkill -f mantle'"
t deny $'echo "it\'s on"; cargo test -p shared; echo \'done\''
t deny $'# don\'t wait\ncargo test -p shared\necho \'done\''
t deny $'git commit -m "it\'s fixed" && cargo test -p shared && echo \'done\''
t deny $'echo it\\\'s; git stash; echo \'done\''
t allow $'# don\'t run cargo test here\njust check'
t allow $'"$(git config mantle.buildWrapper)" \\\n    cargo test -p shared'
t deny $'/x/cargo.sh cargo test -p renderer \\\n    --lib'
t deny $'# a comment never continues \\\ncargo test -p shared'
[ "$fails" = 0 ] && echo "agent-hooks: all cases pass"
exit "$((fails > 0))"
