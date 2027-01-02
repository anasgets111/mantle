# Runtime

What runs a config: the Lua VM and its libraries, how `require` finds modules, what a reload
re-runs and what it keeps, and the limits the engine enforces. Read it before splitting a config
into modules, when a reload does something unexpected, or when a log line names a budget.

Only `shell.lua` is required. This layout puts the bar in `bar.lua` and its clock in
`widgets/clock.lua`:

```lua,fragment
-- shell.lua
local bar = require("bar")
return { bar }
```

```lua,fragment
-- bar.lua
local clock = require("widgets.clock") -- widgets/clock.lua

return panel {
    id = "bar",
    layer = "top",
    anchor = { top = true, left = true, right = true },
    height = 32,
    background = "#1e1e2eff",
    child = row { padding = 8, children = { clock } },
}
```

```lua
-- widgets/clock.lua
return text {
    content = mantle.clock:map(function(clock)
        return os.date("%H:%M", clock.time)
    end, ""), -- "" until the first push
    foreground = "#cdd6f4ff",
}
```

Saving any of the three re-runs `shell.lua` in place, and the edited module is loaded fresh.

## The VM

Mantle runs as two processes ([glossary](../glossary.md)). The **Supervisor** is the `mantle`
process: it owns the backends, watches the config and restarts the other one. The **Renderer**
holds the Lua VM, the scene and the Wayland connection, all on one thread. There is one Lua 5.5 VM
per [generation](#evaluation-reload-and-generations). Anything that blocks it freezes every surface
on every monitor, so the blocking parts of the standard library are removed (ADR-0048).

| Library | Available | Missing |
| :--- | :--- | :--- |
| Base | `assert`, `collectgarbage`, `error`, `getmetatable`, `ipairs`, `load`, `next`, `pairs`, `pcall`, `print`, `rawequal`, `rawget`, `rawlen`, `rawset`, `require`, `select`, `setmetatable`, `tonumber`, `tostring`, `type`, `warn`, `xpcall`, `_G`, `_VERSION` (`"Lua 5.5"`). `warn` logs like `log.warn`, on by default; `warn("@off")` / `warn("@on")` toggle it | `dofile`, `loadfile` |
| `coroutine` | `close`, `create`, `isyieldable`, `resume`, `running`, `status`, `wrap`, `yield` | None |
| `string` | `byte`, `char`, `dump`, `find`, `format`, `gmatch`, `gsub`, `len`, `lower`, `match`, `pack`, `packsize`, `rep`, `reverse`, `sub`, `unpack`, `upper`. Strings have the usual `("x"):upper()` metatable | None |
| `table` | `concat`, `create`, `insert`, `move`, `pack`, `remove`, `sort`, `unpack` | None |
| `math` | `abs`, `acos`, `asin`, `atan`, `ceil`, `cos`, `deg`, `exp`, `floor`, `fmod`, `huge`, `log`, `max`, `maxinteger`, `min`, `mininteger`, `modf`, `pi`, `rad`, `random`, `randomseed`, `sin`, `sqrt`, `tan`, `tointeger`, `type`, `ult`, plus `frexp` and `ldexp` | `atan2`, `cosh`, `log10`, `pow`, `sinh`, `tanh`, which Lua 5.5 removed |
| `utf8` | `char`, `charpattern`, `codepoint`, `codes`, `len`, `offset` | None |
| `package` | `config`, `cpath` (unused), `loaded`, `path` (the config directory only), `preload`, `searchers` (the Lua file searcher only), `searchpath` | `loadlib` exists but raises. C modules never load |
| `os` | `clock`, `date`, `getenv`, `time`. `require("os")` returns the same four | `difftime`, `execute`, `exit`, `remove`, `rename`, `setlocale`, `tmpname` |
| `io` | Nothing | The whole library. `require("io")` fails too |
| `debug` | Nothing | The whole library. `debug.traceback` included |
| FFI, native modules | Nothing | All |

`load` accepts text and precompiled chunks. Use `require` for Lua files in the config directory.
`dofile` and `loadfile` are unavailable because they read files on the render thread. To read other
files, use [`file.read`](scripting.md#file), or
[`persistent_table`](scripting.md#persistent_table) for JSON the config also writes. To run a program, use `process.run`.
For `os.difftime(a, b)`, write `a - b`.

Mantle runs the garbage collector itself, mostly between frames, so `collectgarbage` settings made by a
config do not last (ADR-0443). An object's `__gc` function runs some time after its last reference is gone, usually
between two frames and, after a reload, often once the new version is on screen.

The engine adds these globals. Every module sees the same ones.

| Global | Kind | Owning page |
| :--- | :--- | :--- |
| `panel`, `window`, `popup`, `lock` | Surface constructors | [surfaces](../surfaces/index.md) |
| `rect`, `row`, `column`, `text`, `icon`, `image`, `path`, `capture`, `shader`, `list`, `textfield` | Node constructors | [nodes](../nodes/index.md) |
| `state`, `computed`, `delay`, `pulse`, `geometry`, `elided`, `image_status` | Signal constructors | [signals](signals.md) |
| `settled` | Animation signal | [animation](animation.md#settled-know-when-a-node-stops-moving) |
| `hover`, `hover_rect`, `pointer`, `drop_hover`, `scroll`, `focused`, `focus_visible`, `has_selection`, `focus_target` | Input signals and the textfield focus handle | [input](input.md) |
| `mantle` | Capabilities and renderer members | [capabilities](../capabilities/index.md) |
| `process`, `session_process` | Processes | [processes](processes.md) |
| `toplevel` | Window move, resize and state requests | [window](../surfaces/window.md#custom-title-bar) |
| `persistent_table`, `file`, `timer`, `interval`, `action`, `json`, `log`, `fuzzy`, `palette`, `fonts`, `icon_theme`, `outputs_file` | Scripting | [scripting](scripting.md) |

## Modules and require

The config is a directory, not a file. `shell.lua` is the entry, and `require` resolves module
names inside that directory only.

| Rule | Detail |
| :--- | :--- |
| Search path | `<config>/?.lua;<config>/?/init.lua`, nothing else. No system Lua paths, no `./` |
| Names | Each `.` in a module name is a `/`: `require("widgets.clock")` loads `widgets/clock.lua`. `require("widgets")` also finds `widgets/init.lua` |
| Cache | `package.loaded` behaves as usual within one evaluation. Every reload drops the config's own modules first, so an edited module is re-read. Standard modules stay |
| Second value | Lua 5.5's `require` returns the module and its file path. In the last position of a table constructor both land in the table |
| Symlinks | `require` follows symlinked files and directories. The reload watcher follows symlinked directories but not symlinked files: saving a file linked from outside the config directory does not reload. Link its directory instead |

Bind every module to a local before listing it, or the file path becomes a surface:

<!-- no-check: two alternative returns in one block do not parse -->
```lua,no-check
return { require("bar") }        -- { bar, "/home/me/.config/mantle/bar.lua" }: fails
local bar = require("bar")
return { bar }                   -- works
```

The failure reads `surface 2 is a string, not a node`, followed by this hint. Parentheses,
`(require("bar"))`, also truncate to one value.

## Evaluation, reload and generations

`shell.lua` returns a surface (`panel`, `window`, `popup` or `lock`), an array of them, `{}`, or
nothing. Running it top to bottom is one **evaluation**. The engine runs it at startup and again
on every reload.

| Term | Meaning |
| :--- | :--- |
| Evaluation | One run of `shell.lua` and whatever it `require`s. Its top level has no CPU budget |
| Reload | An evaluation in the same VM, triggered by a saved file or an output change, then one apply to the live scene |
| Apply | The engine reconciles the new surface list with the scene on screen. A surface whose [fingerprint](../surfaces/index.md#reload-and-structural-fields) changed is rebuilt; everything else updates in place |
| Generation | One Renderer process and its VM. A reload never starts a new one. Only a crash does, when the Supervisor respawns the Renderer |

What triggers a reload:

| Event | Reloads? |
| :--- | :--- |
| A `.lua` or `.frag` file anywhere under the config directory is written, created, renamed in or deleted | Yes, 200 ms after the last event of a burst |
| A save with the same bytes as the last one the watcher saw for that file | No |
| Any other extension (`.json`, images, editor swap files) | No |
| A new subdirectory | Watched from then on, and walked if it already has files |
| An output is added, removed or reconfigured (`mantle.screens` changes) | Yes, at once, by the Renderer itself |
| The whole directory disappears (a `git checkout`) | Watched again once it is back, polled every second |

The watcher follows the config path resolved at startup. Retargeting a symlink later changes
nothing until a restart.

How each failure ends:

| Failure | Result |
| :--- | :--- |
| Startup evaluation raises | No scene. Surfaces paint nothing. `mantle.rescue` is set as below. The next successful reload brings the shell up |
| Startup evaluation succeeds but a property value is invalid | The node uses that property's default and everything else comes up. `mantle.rescue` is set until the value is fixed. The error is logged |
| Startup evaluation succeeds but the scene rejects part of it (a getter raises, a malformed `children`) | Each surface it rejects paints nothing; the others come up. `mantle.rescue` is set. The error is logged |
| Reload evaluation raises (syntax error, runtime error, bad top-level return) | The previous scene stays on screen. [`mantle.rescue`](../capabilities/index.md#renderer-members) becomes `{ is_rescue = true, error_log = "<the error>" }`. The error is logged |
| Reload evaluates but the scene rejects it (bad property value, a map over budget) | The whole reload is refused, even if one surface broke: the previous scene stays. `mantle.rescue` is set. The error is logged, one line per broken node, as [`mantle check`](cli.md#what-check-covers) prints it |
| A live update makes a property value invalid | The node uses that property's default and the update applies. `mantle.rescue` is set until the value is fixed. Logged as an error, once until the message changes |
| A live update fails later (a pushed value breaks a map) | Each surface it breaks keeps its last applied tree; the others, an error banner included, keep updating. `mantle.rescue` is set until a pass applies every surface. Logged as an error, once until the message changes |
| The session lock is refused, or the compositor ends it | `mantle.rescue` becomes `{ is_rescue = true, error_log = "<the reason>" }`. The error is logged ([lock](../surfaces/lock.md)) |
| A reload would recreate the lock surface while locked | Refused with a warning and `mantle.rescue`; save again after unlocking |
| The Renderer crashes | The Supervisor starts a new generation. After three crashes within 60 s, it waits 30 s before the next respawn |
| The Supervisor panics | It logs the panic and starts again under the same pid, with the same arguments, in about a second. A locked session stays locked ([after a panic](#after-a-panic)) |
| The compositor goes away | The Renderer exits with code 71 and the Supervisor shuts down instead of respawning |
| The compositor lacks `wl_compositor`, `wl_shm` or `wlr-layer-shell-v1` | The Renderer logs the missing protocol and exits with code 69, and the Supervisor shuts down instead of respawning |
| A new Renderer speaks another protocol, such as after a package upgrade that changed it | The Supervisor logs both protocol versions and closes the Renderer's connection, so the Renderer exits (or is killed 5 s later), and itself stops as on `SIGTERM`, then re-executes the installed `mantle` with the same arguments. The new one starts cold and retakes a held session lock. If that `mantle` cannot be executed, or its own Renderer speaks another protocol too, it exits with status 76: start `mantle` again once the upgrade finishes |

An error from an engine function, a method on an engine object (`signal:reveal`, `mantle.idle:register_threshold`) or a capability action keeps its leading `file:line:` through `pcall`. Only an unknown capability field omits it there; the logged and `mantle check` forms carry it.

A failed reload, whether it raised or was refused, leaves the shell on screen fully working: its timers,
actions, `on_change` handlers, idle thresholds, `palette` and `file` callbacks and `process.run` children
carry on, and named `state` values, globals and loaded modules go back to what they were. Nothing the
failed run asked for happens: no program starts, no file is written and no capability action is sent.

Two things are not undone: a table from the last run, held in a global or a `state`, that the failed run
edited in place, and a capability it read for the first time, which stays started. Build a new table instead
of editing a shared one at the top level.

What the top level asks for goes out once the reload applies, or at startup as soon as the evaluation
succeeds: first `file.read` and `file.write`, then `process.run`, `process.capture`, `process.detach`,
`persistent_table` and capability actions, `mantle.idle:inhibit` among them, in the order they were called. A
write may still be under way when a program starts, so run a program that reads the file from the write's callback.

`mantle.rescue` clears when a reload applies. A rescue from a failed live update or startup apply
also clears when a later pass over the same scene applies. A config can draw its own error banner:

```lua
local rescue = mantle.rescue

return panel {
    id = "rescue",
    layer = "overlay",
    anchor = { bottom = true, left = true, right = true },
    visible = rescue:map(function(state) return state.is_rescue end),
    background = "#f38ba8ff",
    padding = 8,
    child = text {
        content = rescue:map(function(state) return state.error_log end),
        foreground = "#11111bff",
    },
}
```

### After a panic

A panic is a bug in the Supervisor, not in your config. The shell that comes back is a fresh start, and
`mantle log` shows it; its first line names the log that holds the panic.

- **Locked session.** The compositor covers the screen until the lock screen is back. A suspend during the
  restart is not held for the lock.
- **Lost.** Open notifications, a login or polkit prompt and a `persistent_table` change not yet saved.
- **Programs.** What `process.run` and `session_process` started gets `SIGTERM`, then `SIGKILL` after 5 s, and
  the new config's programs start once those are gone. A package install and `process.detach` programs go on.
- **Repeated panics.** The fourth in a row, each within 60 s of a start, waits 30 s. A start that fails after a
  panic, such as with the system bus down, is tried again every 30 s.
- **Not covered.** A fatal signal, such as a segmentation fault in a library, ends the shell.

## What survives a reload

| Thing | In-place reload | New generation (crash) | Shell stops |
| :--- | :--- | :--- | :--- |
| `state`, `hover`, `hover_rect`, `scroll`, `geometry` values (by name) | Kept. A changed scalar `state` seed re-seeds once the evaluation succeeds ([named state](signals.md#named-state)). A `hover`, `scroll` or `geometry` name that no node binds and no Lua value holds may be dropped, which resets it; that includes a node removed rather than hidden, and one only an unplugged output's tree held. List a `scroll` in [`reset_on_close`](../surfaces/index.md#reset-on-close) for a reset you can rely on | Lost | Lost |
| Plain Lua globals the config assigns | Kept: same VM. One that replaced a global of Lua or the engine, such as `text` or `print`, is put back before each evaluation. All go back to what they were when the reload fails | Lost | Lost |
| Config modules in `package.loaded` | Dropped, re-required. Put back when the reload fails | Lost | Lost |
| Derived signals (`:map`, `computed`, `delay`, `pulse`) | Rebuilt. A pending `delay` or open `pulse` resets | Rebuilt | Lost |
| `persistent_table` (by file) | Same table | Same file, new table | On disk |
| `session_process` (by name) | Keeps running, same table | Keeps running (the Supervisor holds it) | Stopped |
| `process.run` child | Killed with its process group once the new evaluation is applied, just before that one's children start. Its `on_exit(nil)` runs then, after the new top level; no `on_line` follows. Kept when the reload fails | Killed with its process group | Killed |
| `process.detach` program | Unaffected | Unaffected | Unaffected |
| `timer`, `interval` | Replaced once the new evaluation is applied. Kept when the reload fails | Cleared | Gone |
| `action`, `mantle.<cap>:on_change`, `state:on_change`, a derived `:on_change` | Replaced once the new evaluation is applied. Kept when the reload fails | Cleared | Gone |
| `mantle.idle` thresholds | Replaced once the new evaluation is applied. Kept when the reload fails | Cleared | Gone |
| `fonts { ... }` chain | Not re-read | Re-read | Gone |
| `icon_theme` | Re-read; back to the desktop's theme when the call is gone | Re-read | Gone |
| `outputs_file` | Re-read; back to the default path when the call is gone | Re-read | Gone; the file stays |
| Unconfirmed `mantle.outputs:set` | Keeps counting down | Keeps counting down | Undone; after a crash or `SIGKILL`, by the next Mantle in the same compositor session |
| Capability state (`mantle.<cap>`) | Unchanged | Replayed from the Supervisor's last snapshot | Gone |

Top-level side effects run again on every reload. A top-level `timer` chain or long-running
`process.run` is restarted, not doubled, because the old ones are ended first. To keep a program
running through a save, declare it with `session_process` ([processes](processes.md#which-one-do-i-use)).

## Limits and budgets

Config Lua and the renderer share one thread, so the engine bounds how long config code can hold
it.

| Limit | Value | Applies to | When exceeded |
| :--- | :--- | :--- | :--- |
| CPU limit | 50 ms of thread CPU time | Each `:map` and `computed` recompute, each `delay`/`pulse` read, each `on_change` handler, `action` handler and `timer` or `interval` callback. Nested reads share the outermost deadline | The call raises `exceeded the 50ms CPU limit for one evaluation; a runaway loop?`. `pcall` inside the callback does not hide it |
| Frame target | 2.5 ms of thread CPU time | The same evaluations | Nothing fails. The log gets one warning naming the evaluation's CPU time and the computed where most of its Lua instructions ran, or that it ran outside any signal. Each site warns once until the next reload, and a handler with no site shares one warning per reload. A slow getter costs frames |
| Signal nesting | 32 levels | Signal reads nested inside other signal reads (a `map` of a `map` of ..., a computed reading itself) | Raises `signal nesting exceeded its maximum depth of 32 levels` |
| Layout pass | 2 s | One whole pass over the scene, including list `each`s and function `child` builders | The pass fails and every surface keeps its last applied tree |
| Tree depth | 64 levels | Nested nodes in one surface | The pass fails |
| Scalar values | Numbers finite, integers within ±(2^53 − 1), strings at most 64 KiB | `state` seeds, `:set()`, `mantle set`, and number or string node properties. Tables are not checked | `state` and `:set` raise. `mantle set` is refused: it exits 1 and logs a warning. A node property is invalid, as below |
| Numeric properties | `[0, 8192]` logical px for most sizes and each `padding` edge. `[-8192, 8192]` for `translate`, `rotate`, shader `progress`, shadow offset and spread. `opacity` and `origin` `[0, 1]`, `scale` `[0, 64]`, `font_size` `[1, 8192]`. `margin`, `spacing` and icon `size` are unbounded (a tween still clamps them) | Node and surface properties ([nodes](../nodes/index.md)) | A startup or live pass uses the property's default; a reload and `mantle check` fail. Each names the property |
| Array length | 10,000 | `children` of one node, items of one `list` (`items`, and `limit` is clamped to it), runs in one `text` `content`, names in one `icon` `name` | The pass fails; a startup or live pass gives a `content` or `name` its default instead |
| `delay`, `pulse` duration | `[1, 60000]` ms | `delay(signal, ms)`, `pulse(signal, ms)` ([signals](signals.md)) | Raises at the call |
| `timer` and `interval` delay | `[1, 86400000]` ms (one day) | `timer(ms, fn)`, `interval(ms, fn)` ([scripting](scripting.md#timer)) | Raises at the call |
| Action answer | 1 MiB of JSON | What an `action` handler returns | The `mantle call` fails |
| `mantle call` wait | 5 s | The CLI waiting for an answer | The CLI gives up. The handler may still have run |
| Process output line | 64 KiB | One line a `process.run` child writes | The line arrives cut; its tail is dropped |
| Reload debounce | 200 ms after the last file event | The watcher | A burst of saves reloads once |
| Respawn brake | 3 Renderer deaths within 60 s | The Supervisor | The next respawn waits 30 s |
| Restart brake | 4 Supervisor panics in a row, each within 60 s of a start | The Supervisor | The next start waits 30 s |

The CPU budget exempts an evaluation's top level, `process.run`, `palette` and idle callbacks, and
input handlers (`on_press`, `on_click`, `on_drag`, `on_drag_out`, `on_wheel`, `on_wheel_x`, `on_drop`, `on_hover`,
`on_link`, `on_key`, `on_key_release`, `on_escape`, textfield callbacks, `on_close_request`, `on_dismiss`). Each can stall every surface.

Keep maps cheap. Build lookup tables once at the top level, which has no budget, and do only an
index and a format inside the map:

```lua
-- Evaluation has no CPU budget: build lookup tables here, once.
local levels = { "empty", "low", "half", "high", "full" }

-- The map runs on every push, well under the 2.5 ms frame target: one check, one index, one format.
local battery_label = mantle.battery:map(function(battery)
    if not battery.present then
        return "" -- no battery on a desktop
    end
    local level = levels[math.min(#levels, battery.percent // 20 + 1)]
    return string.format("%s %d%%", level, battery.percent)
end, "")

return text { content = battery_label }
```

Work that is slow by nature (parsing a large file, searching many entries) belongs in a program
started with `process.run`, whose output callback sets a `state`.

## Output and logging

| Call | Goes to |
| :--- | :--- |
| `print(...)` | The Renderer's stdout, unstamped |
| `log.error/warn/info/debug(...)` | Stamped lines under the `config` subsystem ([log](scripting.md#log)) |
| A raise from any callback: input handlers, `on_close_request`, `on_dismiss`, `on_change`, `timer`, `process.run`, `palette` or idle | A warning |
| A `process.run` or `process.detach` that cannot spawn, a failing `mantle call` | A warning |
| An `icon` with no name the theme has, an image that does not decode | A warning, once per theme for an icon's `name` or list, once per file for an image |

Both streams land in the shell's log file. Read it with [`mantle log`](cli.md). A terminal that
started `mantle` in the foreground also gets a copy.

## How do I…

| Task | Answer |
| :--- | :--- |
| Find out why a reload did nothing | [Debug a reload](#find-out-why-a-reload-did-nothing) |
| Split a config into files | Put modules beside `shell.lua` and bind each `require` to a local, as in the [example at the top](#runtime) |
| Share values between modules | [Share values](#share-values-between-modules) |
| Run something once, not on every reload | [Run once](#run-something-once-not-on-every-reload) |
| Keep a program running across reloads | [`session_process`](processes.md#session_process). A reload kills every `process.run` child |
| Do heavy work without missing the 2.5 ms frame target | Build tables at the top level and keep maps to an index and a format ([example](#limits-and-budgets)). Move anything slower into a program run with `process.run` |
| Name a file shipped beside `shell.lua` | `mantle.config_dir .. "/shaders/wave.frag"`. `os.getenv("HOME")` and the rest of the shell's environment work too |
| Guard code that needs a newer engine | Compare `mantle.version.major`, `.minor` and `.patch` ([renderer members](../capabilities/index.md#renderer-members)) |
| See what `print` wrote | `mantle log`, or `mantle check`, which prints it above its report when the config evaluates |

### Find out why a reload did nothing

| Step | Command | Tells you |
| :--- | :--- | :--- |
| 1 | `mantle check` | Syntax and top-level errors, with file and line. Node and layout errors as laid out with every capability `nil`, then with sample data ([what check covers](cli.md#what-check-covers)) |
| 2 | `mantle log` | `shell.lua re-evaluation failed` (evaluation error) or `the re-evaluated config failed to apply` (layout error, previous scene kept), and errors raised in callbacks |
| 3 | Draw `mantle.rescue` | The evaluation or apply error on screen, as in the [banner above](#evaluation-reload-and-generations) |

### Share values between modules

A module runs once per evaluation, and every later `require` of
it returns the same table. For a value that changes, use a named `state`: the same name gives the
same signal in any module.

```lua,fragment
-- lib/palette.lua: every module that requires it in one evaluation gets this same table.
return {
    accent = "#89b4faff",
    surface = "#1e1e2eff",
    dnd = state("dnd", false), -- named state: one signal per name, from any module
}
```

```lua,fragment
-- shell.lua
local palette = require("lib.palette")

return panel {
    id = "bar",
    layer = "top",
    anchor = { top = true, left = true, right = true },
    height = 32,
    background = palette.surface,
    child = text {
        content = palette.dnd:map(function(on) return on and "silent" or "" end),
        foreground = palette.accent,
    },
}
```

### Run something once, not on every reload

Globals survive a reload, so a global guard runs
once per Renderer start. One set by an evaluation that fails is undone, so it runs again at the next:

```lua
-- A global lives in the VM: it survives reloads and resets when the Renderer restarts.
if not started_at then
    started_at = os.time()
    log.info("renderer started")
end

return panel {
    id = "bar",
    layer = "top",
    anchor = { top = true, left = true, right = true },
    height = 32,
    child = text { content = "up since " .. os.date("%H:%M", started_at) },
}
```

Timers and actions cannot be guarded this way, because every reload clears them. Declare them at
the top level every time. A replacement for a global of Lua or the engine, such as your own `text`,
must also be assigned on every evaluation, because each one starts by putting the original back.

## Gotchas

| Trap | Fix |
| :--- | :--- |
| `return { require("a"), require("b") }` fails with `surface 3 is a string` | Bind each module to a local first |
| `require("lib.json")` from a luarocks install is not found | Only the config directory is searched. Copy the pure-Lua module into it |
| A map raises `exceeded the 50ms CPU limit` | A runaway loop, or work far past the frame target. Move the heavy work to the top level or to `process.run`. The map should only index and format |
| The log warns that an evaluation went over the 2.5 ms frame target | The named signal is slow but still works. Index and format inside it, and move the rest out |
| `dofile` or `loadfile` is nil | Use `require` for Lua modules; read other files with [`file.read`](scripting.md#file) |
| A global counter keeps growing across reloads | Globals live in the VM, and a reload reuses the VM. Use `local`, or `state` when it should persist on purpose |
| A program stops at a save and does not come back | The top level skipped starting it because a global or `state` still said it was running: the old one's `on_exit(nil)` comes after the new top level. Start it on every evaluation, and [let only the current program clear the flag](processes.md#know-whether-a-program-is-running) |
| A config edit to `fonts { ... }` does nothing | The font chain is read when the Renderer starts. Restart the shell |
| Saving a `.json` or an image beside `shell.lua` does not reload | Only `.lua` and `.frag` changes trigger a reload |

See also: [cli](cli.md) · [signals](signals.md) · [processes](processes.md) · [scripting](scripting.md) ·
[capabilities](../capabilities/index.md) · [surfaces](../surfaces/index.md) · [glossary](../glossary.md) for
generation, Supervisor and Renderer.

Source: [VM setup and `require`](../../renderer/src/lua/mod.rs),
[reload](../../renderer/src/client/reload.rs), [apply](../../renderer/src/client/resolve.rs),
[watcher](../../supervisor/src/watcher.rs), [budget](../../renderer/src/lua/signal/budget.rs),
[scalar checks](../../renderer/src/lua/marshal.rs), [property ranges](../../renderer/src/layout/node/style/mod.rs),
[respawn](../../supervisor/src/supervisor.rs), [respawn brake](../../supervisor/src/generation.rs).
