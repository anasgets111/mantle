#!/usr/bin/env bash
# Claude Code hooks for agents working in this repo, wired in `.claude/settings.json`. Each turns a
# rule from AGENTS.md or docs/development/delegating.md that agents kept breaking into a check:
#
# - bash:     refuse commands the rules ban, naming the right one.
# - stop:     refuse to let a subagent finish while a build this checkout started still runs: nobody
#             reads the result after it reports. A main agent ends its turn and the exit wakes it.
# - wt-add:   create agent worktrees on `wt/<name>` branches instead of `worktree-agent-*`. With
#             this hook Claude Code no longer deletes an unchanged worktree when its agent stops,
#             so a paused agent resumes in it; the coordinator removes it when landing.
#
# Reads the hook's JSON on stdin; needs jq and perl. Usage: agent-hooks.sh bash|stop|wt-add
set -uo pipefail
input=$(cat)
field() { jq -r "$1 // empty" <<<"$input"; }

deny() {
    jq -n --arg r "$1" '{hookSpecificOutput: {hookEventName: "PreToolUse",
        permissionDecision: "deny", permissionDecisionReason: $r}}'
    exit 0
}

case "${1:-}" in
bash)
    raw=$(field .tool_input.command)
    # Heredoc bodies and quoted text are data (a commit message, a grep pattern), not commands. A
    # string a shell runs with -c is a command, so it stays, unquoted.
    text=$(perl -0777 -pe '
        s/(<<-?[ \t]*([\x27"]?)(\w+)\2)([^\n]*)\n(?:[^\n]*\n)*?[ \t]*\3(?=\n|$)/$1$4/g;
        s/(\b(?:bash|sh|zsh)\s+(?:-\w+\s+)*-\w*c\s+)\x27([^\x27]*)\x27/$1$2/g;
        s/(\b(?:bash|sh|zsh)\s+(?:-\w+\s+)*-\w*c\s+)"((?:[^"\\]|\\.)*)"/$1$2/g;
        # One pass: a quote inside the other kind, a comment or an escape opens nothing. A backslash
        # newline joins two lines, except at the end of a comment.
        s/(\\\n|(?<!\S)#[^\n]*)|(\\.)|\x27[^\x27]*\x27|"(?:[^"\\]|\\.)*"/$1 ? "" : $2 \/\/ "Q"/gse;
    ' <<<"$raw")
    # One command per line, so a rule reads each command of a chain on its own.
    segments=$(sed -E 's/(&&|\|\||;|\|)/\n/g' <<<"$text")
    has() { grep -qP "$1" <<<"$segments"; }
    if has '\b(pgrep|pkill)\b.*(\s-[a-zA-Z]*f[a-zA-Z]*\b|--full)'; then
        deny "pgrep -f / pkill -f match their own command line. Record the pid and wait on it: timeout N tail --pid=PID -f /dev/null (AGENTS.md, Delegating)."
    fi
    if has '(-p|--package)[\s=]+(renderer|supervisor)\b.*\s--lib\b|\s--lib\b.*(-p|--package)[\s=]+(renderer|supervisor)\b'; then
        deny "renderer and supervisor are bin-only crates, so --lib finds nothing. Drop it: cargo test -p renderer <filter>."
    fi
    if has '\bgit(\s+-[Cc]\s+\S+|\s+--\S+)*\s+stash\b(?!\s+(list|show)\b)'; then
        deny "git stash is shared by every worktree of this repo. Commit to your wt/<name> branch, or save a patch: git diff > FILE."
    fi
    if has '\bcargo\s+mutants\b.*--in-place'; then
        deny "Run mutants with just mutants <crate>: it checks for a mutation a killed run leaves behind."
    fi
    # A wrapper is the quoted or unquoted $(git config mantle.buildWrapper), a variable holding it,
    # or cargo.sh itself.
    if grep -P '(^|[\s(])cargo\s+(build|test|clippy|check|doc|run|bench|mutants|nextest)\b' <<<"$segments" |
        grep -vqP 'cargo\.sh|(Q|\$\w+|\$\{[^}]*\}|\))\s+cargo\b'; then
        deny "Builds take the machine-wide lock: prefix each cargo command with \"\$(git config mantle.buildWrapper)\" (AGENTS.md, Delegating). just recipes and git commit take it themselves."
    fi
    ;;
stop)
    # Second attempt in a row: let it through, so a hung job cannot trap the agent.
    [ "$(field .stop_hook_active)" = true ] && exit 0
    cwd=$(field .cwd)
    top=$(git -C "${cwd:-.}" rev-parse --show-toplevel 2>/dev/null) || exit 0
    parent() { sed -E 's/^.*\) \S+ ([0-9]+) .*/\1/' "/proc/$1/stat" 2>/dev/null; }
    # The agent app: the hook's nearest ancestor that is not a shell. Only builds it started count,
    # not an editor's cargo check or another session's build.
    app=$PPID
    while [[ $(cat "/proc/$app/comm" 2>/dev/null) =~ ^(bash|sh|dash|zsh)$ ]]; do app=$(parent "$app"); done
    started_here() {
        local p=$1
        while [ -n "$p" ] && [ "$p" -gt 1 ]; do
            [ "$p" = "$app" ] && return 0
            p=$(parent "$p")
        done
        return 1
    }
    running=""
    for p in /proc/[0-9]*; do
        pid=${p#/proc/}
        case $(cat "$p/comm" 2>/dev/null) in cargo | cargo-mutants | cargo.sh) ;; *) continue ;; esac
        dir=$(readlink "$p/cwd" 2>/dev/null) || continue
        [ "$(git -C "$dir" rev-parse --show-toplevel 2>/dev/null)" = "$top" ] || continue
        started_here "$pid" || continue
        args=$(tr '\0' ' ' 2>/dev/null <"$p/cmdline")
        running+="$pid ${args:0:80}"$'\n'
    done
    if [ -n "$running" ]; then
        printf 'A build started in this checkout is still running:\n%sWait on its pid (timeout N tail --pid=PID -f /dev/null) and report the result; finishing now leaves it unread.\n' "$running" >&2
        exit 2
    fi
    ;;
wt-add)
    name=$(field .name)
    cwd=$(field .cwd)
    [ -n "$name" ] || { echo "agent-hooks: no worktree name in input" >&2; exit 1; }
    # From a linked worktree, still nest under the main checkout.
    common=$(git -C "${cwd:-.}" rev-parse --path-format=absolute --git-common-dir) || exit 1
    root=$(dirname "$common")
    path="$root/.claude/worktrees/$name"
    branch="wt/$name"
    if [ -d "$path" ]; then
        # Resume only a real worktree on its branch; a leftover directory would land the agent in
        # whatever checkout contains it.
        [ "$(git -C "$path" rev-parse --show-toplevel 2>/dev/null)" = "$path" ] &&
            [ "$(git -C "$path" branch --show-current)" = "$branch" ] ||
            { echo "agent-hooks: $path exists but is not a worktree on $branch; remove it" >&2; exit 1; }
        echo "$path"
        exit 0
    fi
    if git -C "$root" show-ref -q --verify "refs/heads/$branch"; then
        git -C "$root" worktree add -q "$path" "$branch" >&2 || exit 1
    else
        git -C "$root" worktree add -q -b "$branch" "$path" main >&2 || exit 1
    fi
    echo "$path"
    ;;
*)
    echo "usage: agent-hooks.sh bash|stop|wt-add" >&2
    exit 2
    ;;
esac
exit 0
