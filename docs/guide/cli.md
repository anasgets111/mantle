# CLI

The `mantle` binary starts the shell, checks a config without starting it, and lets a
compositor keybind reach a running shell. Reach for `set`/`toggle` when a key should change what
the shell shows, and `call` when it should make the shell do something.

A keybind workflow. The config declares the names:

```lua
-- `mantle toggle launcher_open` flips it; `mantle set launcher_open false` closes it.
local launcher_open = state("launcher_open", false)

-- `mantle toggle modal settings` opens "settings", or closes it when it is already open.
local modal = state("modal", "")

-- `mantle call volume.up` or `mantle call volume.up 10`.
action("volume.up", function(step)
    local audio = mantle.audio:get()
    for _, sink in ipairs(audio and audio.sinks or {}) do
        if sink.active and sink.volume then
            local volume = math.max(0, math.min(100, sink.volume + (step or 5)))
            mantle.audio:set_volume(sink.id, volume)
            return string.format("%d%%", math.floor(volume + 0.5))
        end
    end
    error("no default output yet")
end)

return panel {
    id = "launcher",
    layer = "overlay",
    keyboard_interactivity = "on_demand",
    visible = launcher_open,
    width = 480,
    height = 320,
    background = "#1e1e2eff",
    child = text {
        content = modal:map(function(name) return name == "" and "launcher" or name end),
        foreground = "#cdd6f4ff",
    },
}
```

The compositor binds keys to the commands; `volume.up` stands for an [`action`](scripting.md#action) your config
defines. Hyprland (`hyprland.conf`):

```text
bind = SUPER, Space, exec, mantle toggle launcher_open
bind = SUPER, Escape, exec, mantle set launcher_open false
bind = SUPER, Comma, exec, mantle toggle modal settings
bind = , XF86AudioRaiseVolume, exec, mantle call volume.up
```

Hyprland with a Lua config (0.56+):

```text
hl.bind("SUPER + Space", hl.dsp.exec_cmd("mantle toggle launcher_open"))
hl.bind("SUPER + Comma", hl.dsp.exec_cmd("mantle toggle modal settings"))
hl.bind("XF86AudioRaiseVolume", hl.dsp.exec_cmd("mantle call volume.up"))
```

niri (`config.kdl`, inside `binds { }`):

```text
Mod+Space repeat=false { spawn "mantle" "toggle" "launcher_open"; }
Mod+Escape { spawn "mantle" "set" "launcher_open" "false"; }
Mod+Comma repeat=false { spawn "mantle" "toggle" "modal" "settings"; }
XF86AudioRaiseVolume allow-when-locked=true { spawn "mantle" "call" "volume.up"; }
```

In a terminal, `mantle call volume.up 10` prints the handler's return value, such as `60%`.

## Commands

| Command | Does |
| :--- | :--- |
| `mantle` | Starts the shell in the foreground. Stops on Ctrl-C or `SIGTERM` |
| `mantle -d` | Starts the shell in its own session with no terminal, waits until it is running (up to 5 s), prints its pid and returns. Its output goes to `mantle log` |
| `mantle init [--force]` | Creates the config directory. Writes `.luarc.json` and a starter `shell.lua`, keeping any that exist unless `--force`. Points lua-language-server at the type stubs: an installed package's, else writes current stubs to `$XDG_DATA_HOME/mantle/lua-meta` |
| `mantle check` | Evaluates and lays out the config once without Wayland and exits. See [What check covers](#what-check-covers) |
| `mantle log [-f]` | Prints a shell's stdout and stderr. `-f` keeps printing until that shell exits |
| `mantle list` | Prints running shells, oldest first: `PID`, `UPTIME`, `DIR` (the instance directory) and `CONFIG` |
| `mantle stop` | Sends the shell `SIGTERM` and waits up to 10 s for it to exit. Exits non-zero if it is still running |
| `mantle set <name> <value>` | Writes the running config's `state(name, ...)` and waits for the shell to accept it |
| `mantle toggle <name>` | Flips that state. It must hold a boolean |
| `mantle toggle <name> <value>` | Sets the state to `value`. If it already holds `value`, restores the `initial` its `state(name, initial)` declares |
| `mantle call <name> [args...]` | Runs the config's `action(name, fn)` with `args`, waits for it and prints what it returned |
| `mantle call` | Prints each `action` name the running config declares, one per line, sorted. After a failed reload, the actions [it left](runtime.md#evaluation-reload-and-generations) |
| `mantle input <surface> <verb> ...` | Sends synthetic pointer or keyboard input to one surface of the running config, for testing. See [Injecting input](#injecting-input) |
| `mantle set`, `mantle toggle` | Prints each `state` the running config declares, sorted, as `name<TAB>value`. The value is JSON with strings quoted, so passed back as one argument, `mantle set <name> <value>` restores it: `"true"` stays a string. A value JSON cannot hold (a function, a number-keyed table that is not a list) prints the name alone. After a failed reload, the states of the scene still on screen |
| `mantle -V`, `--version` | Prints `mantle <version>` |
| `mantle -h`, `--help` | Prints the built-in help |

Flags and the command may come in any order. `-V` and `-h` win over anything after them.

## Flags

| Flag | With | Does |
| :--- | :--- | :--- |
| `-c <dir>`, `--config <dir>`, `--config=<dir>` | Everything except `list` | The config directory. A path to a file (`shell.lua`) means its directory, with a notice. A relative path is made absolute |
| `-d`, `--detach` | Run only | Detached start, as above |
| `-v`, `--verbose` | Run only | Raises the log level. Repeat or group: `-v`, `-vv`, `-vvv` |
| `--profile[=SECS]` | Run only | Logs idle-loop, heap and PSS/GPU memory reports and the live task count every `SECS` seconds, default 60, with each capability's last snapshot as `name=<bytes>B/<sent>/<deduped>`: pushes sent to the renderer and pushes dropped as equal to the last, since start. Implies `-v` |
| `--force` | `init` only | Overwrites `.luarc.json` and `shell.lua` |
| `-f`, `--follow` | `log` only | Follows the log until its shell exits |
| `--pid <pid>`, `--pid=<pid>` | `set`, `toggle`, `call`, `input`, `log`, `stop` | Addresses the shell with that pid, as `mantle list` shows it. Refused together with `-c` |

A flag given to a command it does not apply to is an error, not ignored.

Log levels for a run:

| Flags | Prints |
| :--- | :--- |
| none | Errors, warnings, and start, reload, respawn and stop notices |
| `-v` | Also info |
| `-vv` | Also debug |
| `-vvv` | Also the noisiest debug lines. More `v`s change nothing |

`MANTLE_LOG` overrides the default level: `MANTLE_LOG=debug`, or per subsystem,
`MANTLE_LOG=warn,wayland=debug`. Levels are `off`, `error`, `warn`, `notice`, `info`, `debug`
(same as `debug1`) and `debug2`. An unknown entry is ignored with a warning. The config's own
`log.*` lines print at every level unless `MANTLE_LOG` names `config=<level>`.

Each log line reads `HH:MM:SS LEVEL subsystem: message`. Renderer lines prefix the subsystem with
`renderer/`, config lines use `config`, and `print` output is written as is. The subsystem is the
name `MANTLE_LOG` filters on (`renderer/wayland: ...` is `wayland`).

## Environment variables

| Variable | Read by | Effect |
| :--- | :--- | :--- |
| `MANTLE_CONFIG_DIR` | Every command | The config directory, below `-c` in [precedence](#which-config-and-which-shell) |
| `XDG_CONFIG_HOME`, `HOME` | Every command | The default config directory, `$XDG_CONFIG_HOME/mantle` or `~/.config/mantle` |
| `XDG_RUNTIME_DIR` | Run, `list`, `log`, `set`, `toggle`, `call`, `input`, `stop` | Required. Instance directories live under `$XDG_RUNTIME_DIR/mantle/` |
| `XDG_CACHE_HOME` | Run | Holds the package lists [`updates`](../capabilities/updates.md#backend) checks against, and shared thumbnails. Default `~/.cache` |
| `XDG_DATA_HOME` | `init` | Where stubs go when no package provides them. Default `~/.local/share` |
| `MANTLE_LOG` | Run | Log filter, as above. Overrides the `-v` level |
| `MANTLE_DUMP_LAYOUT=<instance>` | Run, with `-vvv` | Logs every visible node's kind, rect and text on that surface instance (`bar@eDP-1`) after each layout pass |
| `RUST_BACKTRACE=1` | Run | Adds a backtrace to a logged panic |
| `__EGL_VENDOR_LIBRARY_DIRS`, `__EGL_VENDOR_LIBRARY_FILENAMES` | Run | Your own EGL vendor choice. When neither is set and every GPU uses the `nvidia` driver, the Renderer loads only NVIDIA's vendor |

The Supervisor sets `MANTLE_INSTANCE_DIR`, `MANTLE_GENERATION_ID`, `MANTLE_VERBOSE`,
`MANTLE_PROFILE` and `MANTLE_CHECK` on the Renderer it starts. They are internal; setting them by
hand does nothing useful.

## Binaries

| Binary | Role |
| :--- | :--- |
| `mantle` | The Supervisor (the long-lived process that owns backends and restarts the Renderer) and every command on this page |
| `mantle-renderer` | The Renderer (the process holding the Lua VM and drawing the surfaces; see [runtime](runtime.md#the-vm)). `mantle` starts it from its own directory, one per generation. Run by hand, it prints a notice and exits 2 |

Both must come from the same build. After rebuilding one, rebuild both.

## Which config and which shell

The config directory resolves in this order, once at startup. Symlinks are resolved then, so
retargeting one later does not move a running shell.

| Order | Source |
| :--- | :--- |
| 1 | `-c` / `--config` |
| 2 | `$MANTLE_CONFIG_DIR`, naming the directory itself |
| 3 | `$XDG_CONFIG_HOME/mantle`, when `$XDG_CONFIG_HOME` is absolute |
| 4 | `$HOME/.config/mantle` |

Several shells can run at once. Each running `mantle` holds an **instance directory**,
`$XDG_RUNTIME_DIR/mantle/<pid>-<start ms>/`, with its control socket, its log (`shell.log`), the
config path it runs, and a lock that marks it as running. `mantle list` prints its name under `DIR`.
Client commands pick one:

| Command | `--pid` | `-c` | Neither |
| :--- | :--- | :--- | :--- |
| `set`, `toggle`, `call`, `input` | That running shell | The newest running shell on that config, else an error | The newest running shell on the default config, else the newest running shell of any config |
| `log` | That shell, running or stopped | The newest running shell on that config, else its last stopped run | The newest running shell, with a note when several are running, else the last stopped run this login |

A stopped run's log stays until logout clears `$XDG_RUNTIME_DIR`. `mantle log` says so when it
prints one.

## Values and arguments

`set`, `toggle` and `call` read each value as JSON when it parses, else as a plain string.

| Typed | Arrives in Lua as |
| :--- | :--- |
| `true`, `false` | boolean |
| `3`, `-5`, `0.1` | number. A value starting with `-` is a value, not a flag |
| `notifications` | string: not JSON, so taken as is |
| `'"true"'`, `'"3"'` | string, because the JSON quotes survive the shell's |
| `'[1,2]'`, `'{"a":1}'` | table |
| `null` | `nil` |

`call` passes any number of arguments to the handler in order. Its output:

| Handler returns | `mantle call` prints | Exit |
| :--- | :--- | :--- |
| `nil` or nothing | Nothing | 0 |
| A string | The string, unquoted | 0 |
| Any other value | JSON | 0 |
| Raises, blows the [Lua CPU budget](runtime.md#limits-and-budgets), is not declared, or returns over 1 MiB | `` `name` failed: <reason> `` on stderr | 1 |
| No answer within 5 s | A timeout message. The call may still have run | 1 |

The handler contract is in [action](scripting.md#action).

`set` and `toggle` wait for the shell to apply the write, up to 5 s like `call`. The shell refuses
a write to a name the config does not declare, a bare `toggle` on a non-boolean, or a value that fails the
[scalar checks](runtime.md#limits-and-budgets). A refusal prints `` state `name` refused: <reason> ``
on stderr, exits 1 and is also a warning in `mantle log`. What `toggle <name> <value>` compares and restores follows
[named state](signals.md#named-state): scalars compare by value (`1` equals `1.0`), and a table
never equals, so toggling to a table always sets it.

A write that changes the value runs the state's [`on_change`](signals.md#on_change-react-to-a-write)
handlers before the shell repaints, the same as a write from Lua. They run after the command has
its answer, so a raising handler is a warning in `mantle log`, not a refusal.

## What check covers

`mantle check` evaluates `shell.lua` and its `require`s exactly as a start does, with no
Wayland, no GPU, and every capability reading `nil`. `mantle.screens` holds one 1920x1080 output,
`DP-1`, so a loop that builds a panel per monitor builds one. Then it lays every surface out five times with the
real layout code, on that output plus one per `output` name a panel pins:

| Pass | Capabilities read | Catches |
| :--- | :--- | :--- |
| `before capability data` | `nil`, as at start before the first push | A `:get()` that forgets the `nil` case |
| `with sample capability data` | One sample push each: every list has one entry, every optional field is set, every string is `"sample"`, every integer `1`, every boolean `true`, every enum its first variant | Typos and bad properties in a list `each` or a branch that only shows with data |
| `with alternate sample data` | The same push with every boolean `false` and every enum its last variant | A branch taken only on `false` or a later variant, such as unmuted audio or a launcher that drops `no_display` entries |
| `with empty sample lists` | The first push with every list and map empty | An empty-state branch, such as "No notifications" |
| `with optional data missing` | The first push with every optional field absent | A read that forgets an optional field can be `nil`, such as `battery.time_to_full + 1` |

In the sample passes, reading a field a capability's state does not have raises, naming the
nearest one: ``mantle.audio:get().sinks[1] has no `volum`: did you mean `volume`?``. A running shell
reads `nil` there, so a field removed by an engine update fails the check instead of hiding. An
`on_change` handler, on a capability, a state or a mapped value, runs as in a running shell, but its
error fails the pass; a running shell only logs it.

It prints `<path>: ok, N surface(s)` and one `<role> <id>` line per surface, preceded by anything
the config `print`ed, then one `warning:` line per outer shadow the surface cuts off by 4 px or
more, naming the side and the room it needs. A [`persistent_table`](scripting.md#persistent_table)
key that `defaults` lacks but nearly spells also gets a `warning:` line, with the name it probably meant. A hidden surface is checked laid out as if shown, alone,
after the passes: nothing it runs changes the exit status or the errors. Checking it pushes its
pass's sample data again, so `on_change` handlers run, and print, a second time. One hidden in every pass
whose content fails to lay out shown, or whose pass's sample data or layout fails to run again for
it, gets a `hidden <role> "<id>" not checked` warning with the error. A warning leaves the exit status at 0, and a side
where a `panel` meets the output edge is skipped. An error prints as `<config dir>: <error>` and exits 1; files in it are named
relative to the config directory. A layout error leads with the line that built the failing node
and its kind (`text[1]`, with its index among `children`), then gives the path down to its parent
and the surface instance. An error that only some passes hit ends with those passes on a line of
its own, `(<pass>, <pass>)`; one every pass hits, such as a typo, names none. With more than one
broken node, `<error>` is `N nodes failed:` and then one node per line: the first 20, then `and N more`. A
mistake repeated on every output, or by every item of a `list`, is listed once. The path names the
line that built each node (a lone `child` has no index) and, for a failing `:map` or `computed`,
the line that created the signal:

```text
/home/me/.config/mantle: widgets/bar.lua:4: attempt to perform arithmetic on a nil value
stack traceback:
	widgets/bar.lua:4: in field 'build'
	shell.lua:2: in main chunk
/home/me/.config/mantle: shell.lua:2: text[1]: no property `contnet`; did you mean `content`? (at panel (shell.lua:7) > row (shell.lua:7) on `bar@DP-1`)
/home/me/.config/mantle: shell.lua:9: text: invalid value for `content`: Signal getter on a `text` node failed: signal created at shell.lua:3: shell.lua:4: attempt to index a number value (local 'n') (at panel (shell.lua:9) on `bar@DP-1`)
stack traceback:
	shell.lua:4: in function <shell.lua:3>
```

| Caught | Not caught |
| :--- | :--- |
| Lua syntax errors, in any required module | Handler errors: `on_click`, `action` and `timer` never fire. An `on_change` does run when a sample push changes its value, and its error fails the check. At run time a raising handler logs `... (defined at file:line)`, and identical repeats fold into `raised again (N times)` |
| Runtime errors at the top level of `shell.lua` and its modules | Branches that need a particular value: the samples take the first enum value, `true` (`false` for an application's `no_display`) and non-empty lists |
| A top-level return that is not surfaces, including `require`'s second value | `process.run` output: commands are queued and never run |
| Surface and node properties: unknown names, wrong value types, bad colours, out-of-range sizes | Fonts, images, shaders and the compositor's response |
| Errors in `:map`, `computed`, list `each`s and function `child` builders, with `nil` and with sample capabilities | Sizes that only fail on a smaller or scaled output |
| More than one `lock`, and a missing `shell.lua` | |

When the stubs `mantle init` wrote differ from this `mantle`, `check` also prints one line asking
you to run `mantle init` again.

Under an error line that starts with `file.lua:N:`, `check` prints that source line, trimmed, after `    | `.

It starts no programs and writes no state. On failure it prints only the error, not the config's
`print` output.

## Injecting input

`mantle input <surface> <verb> ...` feeds events to one surface through the code real input runs:
hit testing, hover, `on_press`, `on_click`, `on_drag`, `on_wheel`, focus and `textfield` editing. It
never reaches another client, moves the real pointer or cursor, or takes the compositor's keyboard
focus.

| Verb | Sends |
| :--- | :--- |
| `move X Y` | Pointer motion to `X`, `Y`: logical pixels in the surface |
| `press [button]`, `release [button]` | A button edge at the last position; `button` is `left` (default), `right` or `middle`. Needs a `move`, `click`, `drag` or `wheel` on that surface first |
| `leave` | The pointer leaving the surface: hover is written off, a held `on_drag` ends and an armed click is dropped |
| `click X Y [button]` | `move`, `press`, `release` |
| `drag X1 Y1 X2 Y2 [button]` | `move` to the start, `press`, `move` to the end, `release`: an `on_drag` runs `"start"`, `"move"` and `"end"` |
| `wheel X Y DY` | `DY` notches at `X`, `Y`, positive scrolling down. `on_wheel` gets the negated count, as for a real wheel |
| `key <combo>` | One key press and its release: `Return`, `Down`, `a`, or with modifiers, `ctrl+a`, `shift+Tab`. Only `ctrl` and `shift` are modifiers; names are xkb keysyms in any case. `on_key` sees `alt` and `super` as not held |
| `type <text>` | The text as one commit, as an input method or a paste delivers it, so `max_length` and `on_change` apply. Fails when no `textfield` in that surface is focused, or the text is empty or holds a control character |

`<surface>` is the id the config declares. A surface with an instance per output is named
`id@output`; the bare `id` works only while one instance is shown. A hidden surface is not found.
Click a `textfield` to focus it, then `type` or `key`; each command is one request, and the scene
re-resolves between requests, not between the steps of one.

A click or `key` can change which field or control that surface has focused. Focus on another
surface is kept, unless the injection focuses something of its own: one field holds focus at a time. Pointer state stays where injected input left it, hover and `pointer(name)`
included, until a `leave` or real pointer motion; a `press` with no `release` stays held the same way.

Refused, with an error on stderr and exit 1:

- a `lock` surface;
- a press or release over a `secure_submit` field or a `submits_secure = true` node, and any `key` or `type`
  while a `secure_submit` field holds focus, including the real keyboard's;
- `ctrl+c` and `ctrl+v`, which need the compositor's clipboard;
- an unknown, ambiguous or hidden surface, a pointer button with no position, a bad combo or a
  modifier other than `ctrl` and `shift`.

Injected presses carry no compositor serial. A `popup` with `grab = true`, or `toplevel(id):move()`,
`:resize()` and `:show_menu()` called from the press, warn in `mantle log` and do nothing; the rest
of the press runs.

## Exit codes

| Code | When |
| :--- | :--- |
| 0 | Success. For `set` and `toggle`: the shell applied the write |
| 1 | The command failed. It prints the reason on stderr: no shell running, no shell with that `--pid`, `XDG_RUNTIME_DIR` unset, the socket unreachable, no log this login, `check` found an error, `call` failed or timed out, `set` or `toggle` was refused or timed out, `input` was refused or timed out, `-d` could not start the shell (not running within 5 s, or it exited), `init` could not write a file |
| 76 | An upgrade changed the protocol to the shell process, and `mantle` could not re-execute the installed version, or that version's shell process speaks another protocol too. Start `mantle` again once the upgrade finishes ([runtime](runtime.md)) |
| 2 | Bad arguments: unknown flag, missing name or value, a non-numeric `--pid`, `--profile=0`, a flag the command does not take, `--pid` with `-c`, `-c` with `list`. It prints `mantle: <reason>` and the help text. Also `mantle-renderer` run by hand |

## How do I…

**…wire a keybind?** Declare a `state` or an `action`, then bind the command in the compositor, as
in the [example at the top](#cli). Use `set`/`toggle` to change what is shown, `call` to make the
shell act. niri's `repeat=false` keeps a held key from toggling repeatedly.

**…start or stop the shell?** Start it from the compositor ([run the shell](installation.md#run-the-shell)),
which gives it `XDG_RUNTIME_DIR` and the Wayland socket. From a terminal, `mantle -d` starts it
and gives the prompt back. Under a systemd user session it runs in a scope of its own, so closing
the terminal, or the app it runs in, leaves the shell running. Stop it with Ctrl-C in the foreground, or `mantle stop` (`-c` or
`--pid` picks one of several). A config stops its own shell with
`process.detach("mantle", { "stop", "--pid", tostring(mantle.pid) })`, which outlives the
shell it stops.

**…read the logs?** `mantle log` prints the whole log of the current shell. `mantle log -f` follows
it. Errors raised in callbacks are warnings, so they show by default. For more detail, restart with
`mantle -v` (info) or `mantle -vv` (debug). `mantle log | grep 'renderer/config: '` keeps only the config's own `log.*`
lines.

**…debug a reload that did nothing?** Run `mantle check`, then `mantle log`. The full sequence is
in [runtime](runtime.md#find-out-why-a-reload-did-nothing).

**…target one of two running shells?**

```text
$ mantle list
PID     UPTIME  DIR                    CONFIG
4120    2h13m   4120-1727170000000     /home/me/.config/mantle
9051    41s     9051-1727177900000     /home/me/src/mantle-test
$ mantle --pid 9051 toggle launcher_open
$ mantle -c ~/src/mantle-test call volume.up
$ mantle log --pid 9051 -f
```

**…try a config without touching the running shell?** `mantle check -c ~/src/mantle-test` first,
then `mantle -c ~/src/mantle-test` starts a second shell on it. Its surfaces draw beside the
first shell's, so give them other ids or anchors, and address it with `-c` or `--pid`.

**…see what a keybind can reach?** `mantle call` lists the actions and `mantle set` the states
with their values. Both print nothing when the config declares none, so they pipe into a picker:
`mantle call | fzf | xargs mantle call`.

```text
$ mantle set
launcher_open	false
modal	"settings"
```

**…set a string that looks like a number or boolean?** Quote it as JSON: `mantle set label '"42"'`.

**…use an action's answer in a script?** `volume=$(mantle call volume.up)` captures the printed
value, and a non-zero exit means it failed.

**…see which node has the wrong size?** Run `MANTLE_DUMP_LAYOUT=bar@eDP-1 mantle -vvv` and read
`mantle log`. The instance id is the surface `id`, `@`, and the output name.

**…get completion and type checking in an editor?** [Set up a config](installation.md#set-up-a-config).

## Gotchas

| Trap | Fix |
| :--- | :--- |
| `mantle set label true` stores a boolean, `mantle set count 3` a number | Quote JSON strings: `mantle set label '"true"'` |
| `mantle toggle modal` is refused on a string state | A bare toggle needs a boolean. Pass the value: `mantle toggle modal settings` |
| `mantle call x` says no action exists after a broken save | A Lua error in the config clears actions until an evaluation succeeds. Fix the config and save ([runtime](runtime.md#evaluation-reload-and-generations)) |
| `mantle -c dir list` is refused | `list` shows every config's shells; drop `-c` |
| `mantle log -f` exits at once | That shell has stopped. The command printed its last run |
| `XDG_RUNTIME_DIR is not set` | The command runs in an environment without it. Start the compositor from a proper login session |

See also: [runtime](runtime.md) · [named state](signals.md#named-state) ·
[action](scripting.md#action) · [capabilities](../capabilities/index.md) · [glossary](../glossary.md) for
Supervisor, Renderer and generation.

Source: [argument parsing](../../supervisor/src/cli.rs), [commands](../../supervisor/src/main.rs),
[shell selection](../../supervisor/src/instance.rs), [set/toggle/call/input client](../../supervisor/src/control_client.rs),
[state writes](../../renderer/src/lua/signal/globals.rs), [input injection](../../renderer/src/wayland/input/inject.rs), [check](../../renderer/src/check.rs),
[init](../../supervisor/src/setup.rs), [log](../../supervisor/src/log.rs), [levels](../../shared/src/log.rs).
