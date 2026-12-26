# Recipes for building, running and gating Mantle. `just` alone runs `check`.
#
# `run` depends on `build` because the Supervisor finds the Renderer as a filesystem sibling
# (`supervisor/src/generation.rs`), not as a Cargo dependency: `cargo run -p supervisor` launches
# a stale Renderer and reports it as a config error in `shell.lua`, the last place the fault is.

default: check

# Builds take the machine-wide lock named by `git config mantle.buildWrapper`, the one the commit hook
# takes, so a recipe never compiles beside another build. Unset, they run bare.
lock := `git config --get mantle.buildWrapper || true`
locked := if lock == "" { "" } else { "TIMEOUT=${TIMEOUT:-1800} " + lock }

# Both binaries.
build:
    {{locked}} cargo build --workspace

release:
    {{locked}} cargo build --workspace --release

# Sets the workspace version, refreshes what embeds it, dates the changelog's Unreleased section,
# commits (the hook checks) and tags `v{{version}}`. Pushing the tag is left to you: it publishes the release.
tag-release version:
    #!/usr/bin/env bash
    set -euo pipefail
    [[ "{{version}}" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "version must be X.Y.Z" >&2; exit 1; }
    [ -z "$(git status --porcelain)" ] || { echo "commit or stash first" >&2; exit 1; }
    ! git rev-parse -q --verify "refs/tags/v{{version}}" >/dev/null || { echo "v{{version}} exists" >&2; exit 1; }
    awk '/^## /{p = $0 == "## Unreleased"; next} p' docs/changelog.md | grep '[^[:space:]]' >/dev/null || { echo "docs/changelog.md has nothing under Unreleased; the release notes come from it" >&2; exit 1; }
    sed -i '/^\[workspace.package\]/,/^\[/ s/^version = ".*"/version = "{{version}}"/' Cargo.toml
    sed -i "0,/^## Unreleased$/ s//## Unreleased\n\n## {{version}} - $(date +%F)/" docs/changelog.md
    cargo update -w
    just stubs
    git commit -qam "Release {{version}}"
    git tag -a "v{{version}}" -m "v{{version}}"
    echo "tagged v{{version}}; publish with: git push origin main v{{version}}"

# The just-built shell on `config`, which keeps a dev run off `~/.config/mantle`.
run config="share/starter": build
    "${CARGO_TARGET_DIR:-target}/debug/mantle" -c {{config}}

# Records the demo video to `out` (default ~/Videos/mantle-demo.mp4). `demo/director` stops every
# running shell for the take, drives a scratch one on camera, then restarts yours. The swap build
# leads `PATH`, so the demo shell and the `mantle` commands it runs are this build too.
# Env, read by the director (tools/run.sh holds the one-demo-at-a-time lock):
#   MANTLE_DEMO_OUT     video path (`out` sets it)
#   MANTLE_DEMO_FROM    edit to start at, with the code before it already saved (no recording)
#   MANTLE_DEMO_TO      edit after which the take ends
#   MANTLE_DEMO_SHOTS   absolute directory for a screenshot per save and per beat
#   MANTLE_DEMO_MONITOR output the screenshots and recording capture (default: the shell's screen)
#   MANTLE_DEMO_DIR     scratch config directory (default $XDG_RUNTIME_DIR/mantle-demo)
demo out="":
    {{locked}} cargo build --workspace --profile swap
    MANTLE_DEMO_OUT="{{out}}" demo/director/tools/run.sh

# Like `demo`, it stops your shells for the take and restores them after.
[doc('Play the demo from one edit (`09-media`, `typo`, ...) to the end, without recording.')]
preview from:
    {{locked}} cargo build --workspace --profile swap
    MANTLE_DEMO_FROM="{{from}}" demo/director/tools/run.sh

# Plays edits `from` to `to` with screenshots in `target/demo-shots/<from>`. Stops your shells.
[doc('Play the demo from edit `from` to edit `to` and screenshot each beat.')]
preview-beat from to:
    {{locked}} cargo build --workspace --profile swap
    MANTLE_DEMO_FROM="{{from}}" MANTLE_DEMO_TO="{{to}}" \
        MANTLE_DEMO_SHOTS="$(realpath -m "${CARGO_TARGET_DIR:-target}")/demo-shots/{{from}}" demo/director/tools/run.sh

# Headless, stops no shell: planner tests, every checkpoint through `mantle check` at three screens,
# layout fit, typing budget and line length. See `demo/director/tools/check.sh`.
[doc('Validate every demo checkpoint at three screens, layout fit, typing time and line length.')]
demo-check:
    demo/director/tools/check.sh

# Everything a change has to pass before it is done, on what would be committed.
check:
    {{locked}} just staged-only just unmutated fmt-check rust lua types

# Runs `command` on the staged tree. With both staged and unstaged edits, the unstaged ones are saved
# as a patch, reverted, and re-applied on exit. A patch left by a killed run blocks the next.
# Untracked files stay put.
[private]
staged-only +command:
    #!/usr/bin/env bash
    set -euo pipefail
    patch="$(git rev-parse --absolute-git-dir)/unstaged.patch"
    if [ -e "$patch" ]; then
        echo "$patch holds unstaged edits from an interrupted check. Restore them: git apply $patch && rm $patch" >&2
        exit 1
    fi
    if ! git diff --cached --quiet && ! git diff --quiet; then
        git diff --binary >"$patch"
        trap 'git apply "$patch" && rm "$patch" || echo "unstaged edits not re-applied; they are in $patch" >&2' EXIT
        git checkout -- .
        echo "checking the staged tree" >&2
    fi
    {{command}}

# Once per clone: git does not version `.git/hooks`.
hooks:
    git config core.hooksPath .githooks
    @echo "core.hooksPath -> .githooks"

# The renderer's tests and docs shots run again on Mesa's software renderer, so the NVIDIA machine
# tries Mesa's rounding too: a pixel bound measured on one driver has failed on the other.
test:
    {{locked}} cargo test --workspace
    __EGL_VENDOR_LIBRARY_FILENAMES=/usr/share/glvnd/egl_vendor.d/50_mesa.json LIBGL_ALWAYS_SOFTWARE=1 MANTLE_REQUIRE_GL=1 \
        {{locked}} cargo test --workspace --quiet --bin mantle-renderer

# `test`, `lint` and `rustdoc`, the last two beside the test run, which leaves most cores idle. The
# tests build first, so two compiles never overlap. Their output prints only on failure.
[doc('Tests, clippy and rustdoc, overlapped.')]
rust:
    {{locked}} just _rust

[private]
_rust:
    #!/usr/bin/env bash
    set -uo pipefail
    log=$(mktemp)
    trap 'rm -f "$log"' EXIT
    cargo test --workspace --no-run || exit 1
    just lint rustdoc >"$log" 2>&1 &
    side=$!
    status=0
    just test || status=1
    wait "$side" || { cat "$log" >&2; status=1; }
    exit "$status"

lint:
    {{locked}} cargo clippy --workspace --all-targets -- -D warnings

# Rustdoc warnings, which clippy does not check. For a link to a private item, demote it to a plain
# backtick path; never widen visibility for rustdoc.
[doc('Rustdoc warnings, including unresolved intra-doc links.')]
rustdoc:
    RUSTDOCFLAGS="-D warnings" {{locked}} cargo doc --workspace --no-deps

# The book at http://localhost:3000, rebuilt on save.
docs:
    mdbook serve docs --open

# The book as CI publishes it, then every link and anchor in it. `tools/book_links.py` already
# failed the build on a missing file outside `docs/`; lychee covers pages and anchors inside it.
# `print.html` repeats every page, and `404.html` resolves against the site root.
book: archmap
    mdbook build docs
    lychee --offline --include-fragments --no-progress --exclude-path target/book/print.html --exclude-path target/book/404.html target/book

# The interactive architecture map, `docs/development/architecture.html`, read from the code and
# `tools/archmap.toml`. Generated, never committed; fails on a file no box owns or a stale flow anchor.
archmap:
    python3 tools/archmap.py

# `lua` proves a file parses; this proves `share/starter` agrees with `lua-meta`, through the
# engine the author's editor uses (ADR-0081). `lua-meta` is checked alone too, because a library's
# own diagnostics are suppressed -- that hid a `---@return` whose comma made prose a second return
# type. Missing server is a failure, not a skip: a skip once let `just check` go green having
# checked no stub.
[doc('The config and the stubs type-checked against each other.')]
types:
    #!/usr/bin/env bash
    set -euo pipefail
    luals=$(command -v lua-language-server 2>/dev/null || true)
    if [ -z "$luals" ]; then
        luals=$(ls -d ~/.local/share/zed/extensions/work/lua/lua-language-server-*/bin/lua-language-server 2>/dev/null | sort -V | tail -1 || true)
    fi
    if [ -z "$luals" ]; then
        echo "no lua-language-server on PATH or in Zed's extensions. Install it: pacman -S lua-language-server" >&2
        exit 1
    fi
    log=$(mktemp -d)
    trap 'rm -rf "$log"' EXIT
    # `share/starter` ships no `.luarc.json`: `mantle init` writes one pointing at the *installed*
    # stubs, which would overwrite a checked-in copy. Absolute path: a relative one resolves
    # against the workspace being checked.
    printf '{"runtime.version":"Lua 5.4","workspace.library":["%s/lua-meta"],"workspace.checkThirdParty":false}\n' "$PWD" >"$log/starter.luarc.json"
    # `--check` prints diagnostics to stdout mixed with a progress bar it redraws with carriage
    # returns, so capture and replay without the progress chunks on failure. Not
    # `--check_format=json`: only the human form carries the source line.
    check() {
        local out
        if out=$("$luals" --check "$PWD/$1" --checklevel=Warning --logpath="$log" "${@:2}" 2>&1); then
            return 0
        fi
        echo "$1 has type diagnostics:" >&2
        printf '%s' "$out" | tr '\r' '\n' |
            sed -E '/^[[:space:]]*$/d; /^[[:space:]]*Initializing/d; /^[[:space:]]*[>=]+[[:space:]]*[0-9]+\/[0-9]+/d; /^[[:space:]]*Diagnosis complet/d' >&2
        exit 1
    }
    check share/starter --configpath "$log/starter.luarc.json"
    check demo/director --configpath "$log/starter.luarc.json"
    # No library, which is the point: these files declare everything they reference.
    printf '{"runtime.version":"Lua 5.4","workspace.checkThirdParty":false}\n' >"$log/meta.luarc.json"
    check lua-meta --configpath "$log/meta.luarc.json"
    echo "lua-meta type-checks, and the starter and the demo director type-check against it"

lua_dirs := "lua-meta share demo tools/heavy-shell"

# Here, not beside `cargo fmt`, so `lua_dirs` is written once and a Lua-only commit is gated by
# `just lua types` alone. `tools/luafmt.py` says why the formatter is a language server.
[doc('Every Lua file parses and is formatted.')]
lua:
    #!/usr/bin/env bash
    set -euo pipefail
    find {{lua_dirs}} -name '*.lua' -print0 | xargs -0 -n1 luac -p
    echo "all lua parses"
    python3 tools/luafmt.py --check {{lua_dirs}}

# Regenerate every `lua-meta/*.lua` stub and the docs they feed: capability pages from shared
# payload types, node and surface property tables from the renderer's property table.
# Every golden test is named `the_generated_*`. Then show what moved.
stubs:
    UPDATE_STUBS=1 {{locked}} cargo test --workspace the_generated_
    @git diff --stat -- lua-meta docs

# Re-render the docs screenshots that moved past the tolerance, delete orphans, then show what moved.
shots:
    UPDATE_SHOTS=1 {{locked}} cargo test -p renderer every_lua_block_in_the_docs
    @git status --short -- docs/images

# Separate from `lint` because a diff and a warning fail differently, and folding them buries the
# diff. 71266cb and c83e79e landed four unformatted files with `just check` green on both.
[doc('rustfmt as a gate. `just fmt` fixes it.')]
fmt-check:
    cargo fmt --all -- --check

# A killed `cargo mutants --in-place` run leaves its mutation in the source, tagged with this marker.
[private]
unmutated:
    #!/usr/bin/env bash
    if git grep -nF '~ changed by cargo''-mutants ~' -- '*.rs'; then
        echo "a cargo-mutants mutation is still in the source above; restore the original line by hand" >&2
        exit 1
    fi

# cargo-mutants over this branch's diff from main, in one crate. In place, to reuse the warm
# target: a copy rebuilds the crate from scratch. A killed run can leave a mutation behind, which
# `unmutated` catches here and in `just check`.
[doc('Mutation-test the diff from main in one crate; reports when the run proved nothing.')]
mutants crate:
    #!/usr/bin/env bash
    set -uo pipefail
    diff=$(mktemp)
    trap 'rm -f "$diff"' EXIT
    # Serial work commits on main itself: there, its changes are the ones not yet pushed.
    base=main
    [ "$(git branch --show-current)" = main ] && base=origin/main
    git diff "$base"... >"$diff"
    [ -s "$diff" ] || { echo "mutants: no changes against $base; nothing to test" >&2; exit 0; }
    export TIMEOUT=${TIMEOUT:-3600}
    rm -f mutants.out/outcomes.json
    {{locked}} cargo mutants --in-place --in-diff "$diff" -p {{crate}}
    status=$?
    just unmutated || exit 1
    out=mutants.out/outcomes.json
    [ "$status" = 4 ] && echo "mutants: the tests fail on the unmutated tree; fix that first" >&2
    if [ -f "$out" ]; then
        total=$(jq '[.outcomes[] | select(.scenario != "Baseline")] | length' "$out")
        unviable=$(jq '[.outcomes[] | select(.summary == "Unviable")] | length' "$out")
        if [ "$total" = 0 ]; then
            echo "mutants: no mutants in the diff (comments, tests or types only); nothing to report" >&2
        elif [ "$unviable" = "$total" ]; then
            echo "mutants: all $total mutants were unviable, so this run proved nothing; name a test that covers the change instead" >&2
        fi
    fi
    exit "$status"

# Both languages, unlike the gates, because nobody wants two commands to fix a diff.
fmt:
    cargo fmt --all
    python3 tools/luafmt.py {{lua_dirs}}

# `more` are branches already cherry-picked into `branch`. Never pushes. See `tools/land.sh`.
[doc('Check a branch in its worktree, fast-forward main to it, then clear the worktree and branch.')]
land branch *more:
    tools/land.sh {{branch}} {{more}}

# Where `cargo install` put the shell that is actually running.
cargo_bin := env("CARGO_HOME", home_directory() / ".cargo") / "bin"

# Kills the installed shell, plus any process whose executable matches one of `patterns` (globs).
# By the `exe` symlink, never by name: any `pkill -f` pattern holding "mantle" also matches the
# calling shell and takes the terminal down with it, and `pkill -x` cannot tell the `cargo_bin`
# copy from a `target/` one. A replaced binary reads "<path> (deleted)", stripped before matching.
# Returns once every process it signalled has exited; any left after 5 s are named and fail the
# recipe, not SIGKILLed, since a killed Supervisor leaves its sockets and locks behind.
[private]
stop *patterns:
    #!/usr/bin/env bash
    procs=(/proc/[0-9]*)
    # Globbing off only after `/proc` expanded: `patterns` must reach `case` unexpanded.
    set -f
    signalled=()
    for d in "${procs[@]}"; do
        exe="$(readlink "$d/exe" 2>/dev/null)" || continue
        exe="${exe% (deleted)}"
        for p in "{{cargo_bin}}/mantle" "{{cargo_bin}}/mantle-renderer" {{patterns}}; do
            case "$exe" in $p) kill "${d#/proc/}" && signalled+=("${d#/proc/}"); break;; esac
        done
    done
    # A zombie has no readable `exe`, so it counts as gone.
    for _ in $(seq 50); do
        alive=()
        for pid in "${signalled[@]}"; do readlink "/proc/$pid/exe" >/dev/null 2>&1 && alive+=("$pid"); done
        [ ${#alive[@]} -eq 0 ] && exit 0
        sleep 0.1
    done
    echo "still running after SIGTERM: ${alive[*]}" >&2
    exit 1

# What `just swap` builds; `just profile=release swap` builds the shipped binary instead.
profile := "swap"

# The edit-build-swap-restart loop for the compositor-interaction bugs no unit test reaches, and the
# only path that exercises an optimised build. `args` passes through to the new shell, as in
# `just swap --profile=120`.
[doc('Rebuild, swap both binaries under `cargo_bin`, and restart the shell detached.')]
swap args="":
    #!/usr/bin/env bash
    set -euo pipefail
    {{locked}} cargo build --workspace --profile {{profile}}
    # `install` unlinks the destination before writing, so a running binary is no obstacle; the wait
    # is for the old instances to release their sockets and locks.
    just stop
    install -Dm755 "${CARGO_TARGET_DIR:-target}/{{profile}}/mantle"          "{{cargo_bin}}/mantle"
    install -Dm755 "${CARGO_TARGET_DIR:-target}/{{profile}}/mantle-renderer" "{{cargo_bin}}/mantle-renderer"
    "{{cargo_bin}}/mantle" -d {{args}}

# Dev binaries: `[profile.release] strip = true` leaves a capture of bare addresses. The prefix
# holds a *copy* of the Supervisor, since `current_exe` resolves symlinks, beside a wrapper
# standing in for the Renderer; what that wrapper does is the only difference between the modes.
#
# Two heaptrack patches, neither visible in its own output. `exec`, because the Supervisor refuses
# a control-socket claim from any pid but the child it spawned and heaptrack runs its target as a
# child. `setsid`, because `exec` then leaves heaptrack's reader in the group `reap_process_group`
# ends with `killpg`, which truncated the first capture mid-flush.
[doc('Record a heaptrack capture of `renderer` or `supervisor` for `secs`, then restore the installed shell.')]
heaptrack which="renderer" secs="900": build
    #!/usr/bin/env bash
    set -euo pipefail
    case "{{which}}" in renderer|supervisor) ;; *) echo "which: renderer or supervisor" >&2; exit 2;; esac
    # Absolute: the wrappers below run from wherever the shell does.
    target="$(realpath -m "${CARGO_TARGET_DIR:-target}")"
    work="$target/heaptrack"
    mkdir -p "$work/bin" "$work/prefix"
    # heaptrack resolves helpers as `$EXE_PATH/../lib`, so the copy needs that layout.
    ln -sfn /usr/lib "$work/lib"
    # Anchored on `DUMP_HEAPTRACK_OUTPUT=` and on leading whitespace: a bare `"$client" "$@"` also
    # matches heaptrack's gdb branch, and patching that one corrupts it.
    sed -e 's|DUMP_HEAPTRACK_OUTPUT="$pipe" "$client" "$@"|DUMP_HEAPTRACK_OUTPUT="$pipe" exec "$client" "$@"|' \
        -e 's|^    "$INTERPRETER" < $pipe \| $COMPRESSOR > "$output" &|    setsid sh -c "$INTERPRETER < $pipe \| $COMPRESSOR > $output" \&|' \
        -e 's|^    $COMPRESSOR < $pipe > "$output" &|    setsid sh -c "$COMPRESSOR < $pipe > $output" \&|' \
        "$(command -v heaptrack)" > "$work/bin/heaptrack"
    chmod +x "$work/bin/heaptrack"
    cp "$target/debug/mantle" "$work/prefix/mantle"
    if [ "{{which}}" = renderer ]; then
        printf '#!/bin/sh\nexec "%s/bin/heaptrack" -o "%s/renderer" "%s/debug/mantle-renderer" "$@"\n' \
            "$work" "$work" "$target" > "$work/prefix/mantle-renderer"
    else
        # `spawn_group_leader` adds to the inherited environment, so heaptrack's LD_PRELOAD would
        # trace the Renderer too: two writers on one fifo, its "duplicate exe event".
        printf '#!/bin/sh\nexec env -u LD_PRELOAD -u DUMP_HEAPTRACK_OUTPUT "%s/debug/mantle-renderer" "$@"\n' \
            "$target" > "$work/prefix/mantle-renderer"
    fi
    chmod +x "$work/prefix/mantle-renderer"
    rm -f "$work/{{which}}.zst"
    stop() { just stop "$work/prefix/mantle" '*/mantle-renderer'; }
    stop
    if [ "{{which}}" = renderer ]; then
        "$work/prefix/mantle" -d --profile=120
    else
        # Not `-d`: it re-execs detached, and heaptrack would follow the process that leaves.
        setsid "$work/bin/heaptrack" -o "$work/supervisor" "$work/prefix/mantle" --profile=120 >/dev/null 2>&1 &
    fi
    echo "recording {{which}} for {{secs}}s; this is a dev build under heaptrack, so it will be slow"
    sleep {{secs}}
    stop
    # The reader outlived the killpg; give it time to drain the fifo and close the stream.
    sleep 8
    "{{cargo_bin}}/mantle" -d --profile=120
    zstd -t "$work/{{which}}.zst"
    echo "heaptrack_print -f $work/{{which}}.zst --print-leaks -n 15"
