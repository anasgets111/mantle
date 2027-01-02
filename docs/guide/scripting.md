# Scripting

The imperative globals that are neither UI nor processes: keep settings on disk, schedule work,
answer keybinds, and a few utilities. Reach for them from event handlers (`on_click`,
`on_change`, callbacks) or a module's top level. Running other programs is on
[processes](processes.md); everything that renders goes through [signals](signals.md) and
[nodes](../nodes/index.md) instead.

Terms used below (*Supervisor*, *Renderer*, *generation*, *push*) are in the
[glossary](../glossary.md).

## Which one do I use

| To | Use |
| :--- | :--- |
| Run a command, launch an app, or keep a program running | [processes](processes.md) |
| Remember a setting across restarts | [`persistent_table`](#persistent_table) |
| Do something later, or retry | [`timer`](#timer) |
| Repeat every N ms | [`interval`](#interval) |
| Run code from a keybind or script | [`action`](#action) + `mantle call` |
| Parse or write JSON | [`json.decode`](#jsondecode), [`json.encode`](#jsonencode) |
| Write to the shell's log | [`log.*`](#log) |
| Rank search results | [`fuzzy`](#fuzzy) |
| Pull colours out of an image or app icon | [`palette.quantize`](#palettequantize) |
| Build Material 3 colours from a seed, or from an image (`quantize`, then `score`, then `scheme`; [write them to app configs](app-colours.md)) | [`palette.scheme`](#palettescheme), [`palette.score`](#palettescore), [`palette.hct`](#palettehct), [`palette.from_hct`](#palettefrom_hct), [`palette.harmonize`](#paletteharmonize) |
| Read or write a text file | [`file`](#file) |
| Set the font fallback chain | [`fonts`](#fonts) |
| Give the shell its own icon theme | [`icon_theme`](#icon_theme) |
| Choose where kept screen settings are saved | [`outputs_file`](#outputs_file) |

What each one keeps across a reload, a crash and a restart: [runtime](runtime.md#what-survives-a-reload).

## persistent_table

A JSON object on disk, read as one signal per key and written one key at a time.

```lua
local settings = persistent_table {
    path = "~/.local/state/myshell/settings.json",
    defaults = { clock_24h = true, recorder = { fps = 60, audio = "desktop" } },
}

-- Reads its declared default before the first push.
local clock_24h = settings.clock_24h

return panel {
    id = "clock", layer = "top", anchor = { top = true },
    child = rect {
        on_click = function() settings:set("clock_24h", not clock_24h:get()) end,
        children = {
            text { content = clock_24h:map(function(on) return on and "24h" or "12h" end) },
        },
    },
}
```

| Part | Contract |
| :--- | :--- |
| Signature | `persistent_table { path, defaults? }` → store. Another key raises |
| `path` | Absolute, or `~/` under `$HOME`; relative, ending in `/`, or with an empty, `.` or `..` component raises. Its directory is created if missing. |
| `defaults` | Fills missing top-level keys; stored values win. Nested tables are one value and do not merge. Re-sent every evaluation, so a new default lands on reload |
| `store.<key>` | Signal for that key: its `defaults` entry (else `nil`) until `mantle.storage` pushes this file, then the stored value; a key the pushed file lacks reads its `defaults` entry, else `nil` |
| `store:set(key, value)` | Writes one key; `nil` deletes it, and the signal then reads its `defaults` entry (else `nil`). The signal updates on the next push, not inside `set`. The next evaluation writes the default back to the file |
| Identity | One table per file: another call with the same `path` returns it, across reloads too |
| Raw state | `mantle.storage` ([capabilities](../capabilities/storage.md)) |

On disk:

| Behaviour | Detail |
| :--- | :--- |
| Save | 1 s after the last write to that file, at most 2 s after the first unsaved one, and at shell exit; as pretty JSON through a temporary file and rename |
| First run | A missing file is created from `defaults` |
| Outside edits | Watched with inotify. Another writer's version replaces the in-memory one whole, dropping unsaved writes |
| Broken file | Not a JSON object, or unparsable: the last values stay, a warning is logged once, and nothing saves over it until it parses |

## timer

Runs a function once after a delay. To repeat at a fixed rate, use [`interval`](#interval).

```lua
local status = state("status", "checking")
local BACKOFF_MS = { 2000, 4000, 8000 }

local function check(attempt)
    attempt = attempt or 1
    process.run("ping", { "-c", "1", "-W", "2", "1.1.1.1" }, function() end, function(code)
        if code == 0 then
            status:set("online")
        elseif BACKOFF_MS[attempt] then
            status:set("retrying")
            timer(BACKOFF_MS[attempt], function() check(attempt + 1) end)
        else
            status:set("offline")
        end
    end)
end
check()

-- Re-arming from the callback repeats on a varying delay, here aligned to the minute.
local clock = state("clock", "")
local function tick()
    clock:set(os.date("%H:%M"))
    timer(60000 - (os.time() % 60) * 1000, tick)
end
tick()
```

| Part | Contract |
| :--- | :--- |
| Signature | `timer(ms, fn)` → handle |
| `ms` | `1` to `86400000` (one day), fractions allowed, monotonic clock; outside raises |
| `fn` | Called with no arguments under the [Lua CPU budget](runtime.md#limits-and-budgets). A raise or blown budget is logged as a warning |
| Handle | `handle:cancel()` disarms it. A no-op once fired or cancelled. Dropping the handle does not disarm |
| Order | Timers due at the same moment fire in the order they were armed; one may cancel another in the same batch |
| Lifetime | An applied reload clears all timers, including chains armed from callbacks; a failed one keeps them. Timers armed while `shell.lua` loads start once its result is applied |

For a delayed or blinking *value*, `delay` and `pulse` ([signals](signals.md)) need no callback.

### When to use a timer

Each time a timer sets a signal, every `:map` reading it runs again. Once a minute is free; every
33 ms is 30 times a second, forever. Arm a timer as often as the data changes, never per frame.

| To | Use |
| :--- | :--- |
| Retry with backoff, or act once after a delay | `timer` |
| Update a clock | `timer`, re-armed for the next minute, as above |
| Poll something with no capability and no output to follow | `interval` at the slowest rate that stays useful ([poll a command](processes.md#poll-a-command-every-n-seconds)) |
| React to a program's output | Follow it with `process.run` instead of polling ([follow](processes.md#follow-a-long-running-commands-output)) |
| Hide something a few seconds after the last change | `timer`, cancelling the previous handle on each change; or `delay` |
| Show a value late, or blink it | `delay` or `pulse` |
| Move, spin, pulse or morph something | `animate` ([Lua cost](animation.md#lua-cost)) |

## interval

`interval(ms, fn)` → handle. Runs `fn` every `ms` until `handle:cancel()`, with `timer`'s range,
budget, order and lifetime. Turns stay on the original schedule; one that comes late runs once and
the next is `ms` after it, so missed runs never queue. A raise is logged and the next run still
happens. Cancelling from inside `fn` stops it.

```lua
local load = state("load", "")
interval(5000, function()
    file.read("/proc/loadavg", function(text) if text then load:set(text:match("^%S+")) end end)
end)
```

## action

Names a function that `mantle call <name> [args...]` runs, usually from a compositor keybind.
Write a `state` when the shell should look different; call an action when it should do
something.

```lua
-- Keybind: mantle call volume.up 10
action("volume.up", function(step)
    local audio = mantle.audio:get()
    for _, sink in ipairs(audio and audio.sinks or {}) do
        if sink.active and sink.volume then
            local volume = math.max(0, math.min(150, sink.volume + (tonumber(step) or 5)))
            mantle.audio:set_volume(sink.id, volume)
            return string.format("%d%%", math.floor(volume + 0.5))
        end
    end
    return "no output device"
end)
```

| Part | Contract |
| :--- | :--- |
| Signature | `action(name, fn)` → nothing |
| `name` | Any non-empty string; nothing splits on `.`. Empty, or declared twice in one evaluation, raises |
| Arguments, return, failure | As [values and arguments](cli.md#values-and-arguments): each argument JSON-decoded when it parses, the return printed bare or as JSON. A return that is not convertible to JSON fails the call |
| Limits | [Lua CPU budget](runtime.md#limits-and-budgets) |
| Lifetime | Until the next reload applies, which clears them all, so declare at the top level. A failed reload leaves them |

CLI flags such as `--pid`: [cli](cli.md).

## json.decode

`json.decode(text)` → value, or `nil, message`. It never raises on bad input.

| JSON | Lua |
| :--- | :--- |
| `null` field | Absent key |
| `null` array element | A hole: `ipairs` stops there, `#` may still count past it |
| Top-level `null` | `nil`, same as a failure without the message |
| Non-UTF-8 input | `nil, message` |

## json.encode

`json.encode(value)` → string: compact JSON, object keys sorted. It raises on a value JSON cannot
hold, since that is a config mistake rather than bad input.

| Lua | JSON |
| :--- | :--- |
| Table whose keys are all positive integers, `{}` included | Array; a hole inside it is `null`. More than half holes raises |
| Table with string keys | Object |
| Table mixing both, or with other keys | Raises |
| `nil` | `null` |
| Integer, float | `3`, `3.0`: `json.decode` reads each back as it was |
| Function, userdata, a table that contains itself, NaN, infinity, nesting past 127, over 2^20 values, a decoded array given a named key | Raises |

```lua
local body = json.encode({ title = "Backup", done = true }) -- {"done":true,"title":"Backup"}
process.detach("curl", { "-s", "-H", "Content-Type: application/json", "-d", body, "http://localhost:8080/events" })
```

## log

`log.error(...)`, `log.warn(...)`, `log.info(...)`, `log.debug(...)`. Arguments join with tabs
like `print`, and the line is stamped with time, level and the `config` subsystem. All levels
print by default. Filter with `MANTLE_LOG=config=warn` (or `config=off`); read with `mantle log`.

## fuzzy

fzf's scorer for one candidate. Iterating, sorting and tiebreaking stay in Lua.

```lua
local APPS = { "Firefox", "Files", "GIMP", "Terminal", "System Monitor" }
local query = state("query", "")

local results = query:map(function(needle)
    local scored = {}
    for _, name in ipairs(APPS) do
        local score, start = fuzzy(name, needle)
        if score then
            scored[#scored + 1] = { name = name, score = score, start = start }
        end
    end
    table.sort(scored, function(left, right)
        if left.score ~= right.score then return left.score > right.score end
        if left.start ~= right.start then return left.start < right.start end
        return left.name < right.name
    end)
    local names = {}
    for index, entry in ipairs(scored) do names[index] = entry.name end
    return names
end)

return panel {
    id = "launcher", layer = "overlay", keyboard_interactivity = "on_demand",
    child = column {
        width = 320, padding = 12, spacing = 6, background = "#1E1E2E",
        children = {
            textfield { width = "fill", autofocus = true, placeholder = "Search", on_change = function(text) query:set(text) end },
            list { items = results, each = function(name) return text { content = name } end },
        },
    },
}
```

| Part | Contract |
| :--- | :--- |
| Signature | `fuzzy(haystack, needle)` → `score, start` |
| Match | Integer `score` (higher is better) and `start`, the 0-based byte offset of the needle's first character at its earliest in-order hit (the best-scoring one for a one-character needle). For tiebreaks, not highlighting |
| No match | `nil, nil`, also for non-UTF-8 input |
| Empty needle | `0, 0` |
| Case | Smart: an all-lowercase needle ignores case; one uppercase character makes the whole comparison exact. Don't lowercase the query |
| Non-ASCII | A greedy scorer whose scores do not compare with the ASCII path's |

Tie order is the caller's: `table.sort` is unstable, so end the comparator on a unique key.

## palette.quantize

Dominant colours of an image or app icon by Material's quantizers, computed on a background thread. Put a
raster image at `wallpaper.png` in your config directory, or change the path below to an existing
image. The book checks this file-dependent snippet's syntax; the callback runs only in a live
Renderer.

```lua,fragment
local swatches = state("swatches", {})

palette.quantize(mantle.config_dir .. "/wallpaper.png", { depth = 3 }, function(found)
    swatches:set(found or {})
end)

return panel {
    id = "palette", layer = "top", anchor = { bottom = true },
    child = row {
        children = swatches:map(function(list)
            local chips = {}
            for index, swatch in ipairs(list) do
                chips[index] = rect { width = math.max(4, 200 * swatch.share), height = 16, background = swatch.color }
            end
            return chips
        end),
    },
}
```

| Part | Contract |
| :--- | :--- |
| Signature | `palette.quantize(image, opts?, on_done)` → handle |
| `image` | Local raster or SVG file, absolute or `~/` under `$HOME`; a relative path raises. No URL. Or `{ icon = name }`; another key raises |
| `image.icon` | What an [`icon`](../nodes/icon.md) node's `name` takes, looked up the same way: a theme name, a path or a [list of fallbacks](../nodes/icon.md#fallback-names), but no signal. Looked up once, so call again after a theme change |
| SVG | Drawn at `rescale`, at most 512 px, without its `<text>`. `currentColor` counts as black unless the file sets `color` |
| `opts.depth` | `0` to `8`, default `3`: up to `2^depth` colours, fewer when the image has fewer. Out of range raises |
| `opts.method` | `"celebi"` (default; Wu, then k-means in Lab, as matugen does) or `"wu"` (Wu alone, faster, rougher). Another raises |
| `opts` | Only `depth`, `method` and `rescale`; another key raises |
| `opts.rescale` | Longest edge in px before counting, default `128`; `0` is full size, or 512 for an SVG. Negative raises. A cached freedesktop thumbnail that covers it is used instead of decoding |
| `on_done(swatches)` | `{ color = "#RRGGBB", share = 0..1 }` entries, most common first. `share` counts only non-transparent pixels. `nil` on failure, with a logged warning. Runs outside the CPU budget; a raise is logged as a warning |
| Handle | `handle:cancel()` drops the callback; the work still finishes |

An app icon's main colour, with a generic icon for an app that has none:

```lua
local accent = state("accent", "#888888")

palette.quantize({ icon = { "firefox", "application-x-executable" } }, nil, function(found)
    if found then accent:set(found[1].color) end
end)

return text { content = "Firefox", foreground = accent }
```

## palette.scheme

Material 3 colour roles from one seed colour (to write them into other programs' configs: [Colour your apps](app-colours.md)), built by Material Color Utilities at spec 2021 on
the phone platform. Synchronous: one scheme takes about 0.5 ms.

```lua
local roles = palette.scheme("#6750A4", { dark = true, variant = "tonal_spot" })

return rect {
    background = roles.surface_container, padding = 12,
    children = { text { content = "Material", foreground = roles.on_surface } },
}
```

| Part | Contract |
| :--- | :--- |
| Signature | `palette.scheme(seed, opts?)` → roles |
| `seed` | `"#RRGGBB"`; anything else raises |
| `opts.dark` | Boolean, default `false` |
| `opts.variant` | `"tonal_spot"` (default), `"vibrant"`, `"expressive"`, `"fidelity"`, `"content"`, `"neutral"`, `"monochrome"`, `"rainbow"` or `"fruit_salad"`. Another raises |
| `opts.contrast` | `-1` to `1`, default `0`; `1` is high contrast. Out of range raises |
| `opts` | Only those three keys; another raises |
| Roles | A table of 49 `"#RRGGBB"` strings keyed by role in snake_case: `primary`, `on_primary_container`, `surface_container_highest`, … (`PaletteScheme` in the stubs) |

## palette.score

Ranks [`palette.quantize`](#palettequantize) swatches as Material 3 picks a wallpaper's seed:
chromatic colours that cover more of the image, spread across hues. Quantize at depth 6 or 7, so
Score has enough colours to choose from.

```lua,fragment
local roles = state("roles", palette.scheme("#6750A4"))

palette.quantize(mantle.config_dir .. "/wallpaper.png", { depth = 7 }, function(found)
    if found then roles:set(palette.scheme(palette.score(found)[1], { dark = true })) end
end)
```

| Part | Contract |
| :--- | :--- |
| Signature | `palette.score(swatches)` → `{ "#RRGGBB", ... }` |
| `swatches` | `{ color = "#RRGGBB", share }` entries; only the ratios of the `share`s count. A bad colour or a `share` not above `0` raises |
| Result | Up to 4 colours, best first, at least 15° of hue apart. Each is one input swatch's colour as uppercase `#RRGGBB`, so a quantize swatch looks it up by `color`. Colours with chroma under 5 or hues under 1% of the image drop out; with none left it is `{ "#4285F4" }` |

## palette.hct

A colour's hue, chroma and tone in HCT, Material's colour space, which Score and every scheme work
in. A config can rank or filter swatches by its own rule: tonal spot's primary palette uses chroma
36, so a seed far below that comes out muted.

```lua
local seed = "#6750A4"
local hct = palette.hct(seed) -- hue ≈ 299, chroma ≈ 48, tone ≈ 40

return text { content = hct.chroma >= 36 and "vivid" or "muted" }
```

| Part | Contract |
| :--- | :--- |
| Signature | `palette.hct(color)` → `{ hue, chroma, tone }` (`PaletteHct` in the stubs) |
| `color` | `"#RRGGBB"`; anything else, alpha included, raises |
| `hue` | Degrees, `0` to under `360`; a grey still gets a number |
| `chroma` | Colourfulness from `0`. Greys stay under `5`, the cutoff below which Score ignores a colour |
| `tone` | Lightness, `0` (black) to `100` (white) |

## palette.from_hct

`palette.hct`'s inverse: `palette.from_hct{ hue, chroma, tone }` → `"#RRGGBB"`. `hue` wraps, `chroma`
is 0 or more, `tone` 0 to 100, all numbers; anything else raises. A chroma sRGB cannot show at that
hue and tone is reduced to what fits.

```lua
local hct = palette.hct("#6750A4")
return text { content = palette.from_hct { hue = hct.hue, chroma = hct.chroma, tone = 90 } }
```

## palette.harmonize

`palette.harmonize(color, source)` → `"#RRGGBB"`. Moves `color`'s hue toward `source`'s by half the gap,
at most 15°, keeping chroma and tone: Material's way to seat a fixed colour, such as an error red, beside a seed.

```lua
return text { content = palette.harmonize("#FF0000", "#6750A4"), foreground = "#FFFFFF" }
```

## file

Whole-file read and write on a background thread. The config VM has no blocking IO: results arrive
in a callback, like [`palette.quantize`](#palettequantize). Worked example: [Colour your apps](app-colours.md).

| Part | Contract |
| :--- | :--- |
| `file.read(path, on_done)` | `on_done(text, err)`: the text, or `nil` and a message for a missing, unreadable, non-UTF-8 or over-8 MiB file |
| `file.write(path, text, opts?, on_done?)` | Creates parent directories. When the file already holds exactly `text`, writes nothing and calls `on_done(false)`; otherwise replaces it atomically (temporary in the same directory, then rename) and calls `on_done(true)`. On failure `on_done(nil, err)`. `opts = { in_place = true }` truncates and rewrites the same inode, for files another program watches by path. An existing file keeps its mode, a new one gets the default. A crash mid-write leaves a truncated file, and a watcher can read it empty or partial. A callback in the `opts` slot raises: pass `nil` first |
| `path` | Absolute, or `~/` under `$HOME`. Anything else raises at the call |
| Order | Writes run one at a time in call order, so two writes to a path end with the later text. A read does not wait for them: read in the write's `on_done`. A symlink keeps its link and its target is replaced; the file's mode is kept |
| Handle | `handle:cancel()` drops the callback. A started write still lands |
| Reload | Drops pending callbacks, so keep what they touch in named [state](signals.md#named-state). A write begun before the reload still lands. Calls made while `shell.lua` loads start once the reload applies; one that fails drops them and keeps the earlier callbacks |
| `mantle check` | Calls return a handle and do nothing |

## fonts

`fonts { family, ... }` sets the fallback chain every `text` node uses. Each glyph takes the
first family that covers it, except [emoji](../nodes/text.md#emoji), which pick a colour or a plain one.
`files` registers font files the config ships.

```lua
fonts { "Inter", "Symbols Nerd Font", "Noto Color Emoji" }
```

```lua
fonts { files = { "fonts/Caveat-Regular.ttf" }, "Caveat", "Noto Sans" }
```

| Part | Contract |
| :--- | :--- |
| Argument | Dense array of family-name strings, plus an optional `files`. A hole, another named key or a non-string raises |
| `files` | Font file paths: relative to the config directory, absolute, or `~/` under `$HOME`. A family a file holds resolves to it before `fc-match`, ignoring case, in the chain, in a generic name such as `sans-serif` and in a node's `font`, and no installed copy joins it: list each weight and style file you use. An installed file that also holds such a family loads none of its faces, so a family that shares a collection with one (Inter Display beside Inter in `Inter.ttc`) needs its own file registered too. A file joins the fallback order where the chain names its family, or after the chain when it names none. A missing or non-regular file is skipped with a warning, which `mantle check` also reports; so is a file with no font face, at startup only |
| Replacing a file | Loaded font files, registered or installed, stay mapped until restart: overwriting one in place while the shell runs can crash it. Write the new file beside it and rename it over the old one |
| Resolution | Through `fc-match` for a family no file registers. The first family that resolves is the primary and also loads its bold and italic faces; a family with no install is skipped (logged at `-vvv`) |
| Default | Without a call: `sans-serif`, `Noto Sans CJK JP`, `Noto Color Emoji` |
| Per node | A `text` node's `font` goes in front of the chain ([nodes](../nodes/text.md)); `font_variations` sets a variable font's axes ([variable fonts](../nodes/text.md#variable-fonts)) |
| Uncovered glyph | fontconfig is asked for any installed face that covers it |
| SVG `<text>` | Images, icons and file masks draw it with the loaded chain; declare a family it names ([image](../nodes/image.md)) |
| Lifetime | Read once at startup. Last call wins; an edit needs a shell restart |

## icon_theme

`icon_theme(name)` gives the shell its own icon theme. Apps and the desktop's setting keep theirs.

```lua
icon_theme("Papirus-Dark")
```

| Part | Contract |
| :--- | :--- |
| Argument | The theme's directory name under an `icons` directory. An empty name or a path raises |
| Order | Each [`icon`](../nodes/icon.md) name is tried in this theme and the themes it inherits, then in the desktop's theme and its parents, then in `hicolor`, then in `pixmaps`. A `hicolor` this theme inherits waits until after the desktop's theme |
| Not installed | One warning in `mantle log`, and the desktop's theme draws. Installed means an `index.theme` in one of the theme's directories. `mantle check` does not look for it |
| Desktop theme change | Still followed, for the names this theme lacks |
| Lifetime | Read on each load, last call wins. A reload that sets, changes or removes it redraws the icons, one that fails keeps the old theme. A call from a callback has no effect |

## outputs_file

`outputs_file(path)` names the file [`mantle.outputs:keep()`](../capabilities/outputs.md) saves to.

```lua
outputs_file("~/.config/mantle/outputs.json")
```

| Part | Contract |
| :--- | :--- |
| Argument | A file path, absolute or `~/` under `$HOME`. Anything else raises. The directory is created on the first `keep` |
| Default | Without a call: `mantle/outputs.json` under `$XDG_STATE_HOME` or `~/.local/state`. Screens differ per machine, so keep the file out of dotfiles you share |
| Effect | What the file holds is applied once the config loads, before anything reads `mantle.outputs` |
| Lifetime | Read on each load, last call wins. A reload that changes the path applies the new file; it does not undo the old one. A call from a callback has no effect until the next reload |

## How do I…

| Task | Answer |
| :--- | :--- |
| Fetch JSON over HTTP | `curl` through [`process.run`](processes.md#processrun), then [`json.decode`](#jsondecode) the output |
| Poll a command every N seconds | [processes](processes.md#poll-a-command-every-n-seconds) |
| Search as you type | [fuzzy](#fuzzy); for a slow source, debounce the query with [`delay`](signals.md#delay-hold-a-value) |

## Gotchas

| Trap | Fix |
| :--- | :--- |
| A `palette` callback never runs after a save | A reload drops the callbacks of calls still in flight. Call it from the top level so each load repeats it |
| `timer` or `action` declared only inside a callback | An applied reload clears both, so they vanish on the next good save. Declare actions at the top level; start timer chains from the top level too |
| A `timer` re-armed every few milliseconds to move something | Each tick runs Lua and resolves again. Use `animate` ([Lua cost](animation.md#lua-cost)) |
| Two modules declare the same action | Raises. Pick unique names |
| `store.key:get()` right after `store:set` | Still the old value. The signal updates on the next push |
| `store.key` is `nil` at startup | The key has no `defaults` entry and `mantle.storage` has not pushed, or the file lacks it. Give it a default |
| Storing a key named `set` | `store.set` is the method, so that key is unreadable |

See also: [processes](processes.md), [runtime](runtime.md) (reloads, budgets, logging),
[signals](signals.md) (`state`, `delay`), [storage capability](../capabilities/storage.md)
(`mantle.storage`), [cli](cli.md) (`mantle call`, `mantle log`).

Source: [store](../../renderer/src/lua/store.rs),
[storage controller](../../supervisor/src/capabilities/storage/controller.rs), [timer](../../renderer/src/lua/timer.rs),
[action](../../renderer/src/lua/action.rs), [json](../../renderer/src/lua/json.rs), [log](../../renderer/src/lua/log.rs),
[fuzzy](../../renderer/src/lua/fuzzy.rs), [palette](../../renderer/src/lua/palette.rs), [file](../../renderer/src/lua/file.rs),
[scheme](../../renderer/src/lua/scheme.rs), [fonts](../../renderer/src/lua/fonts.rs).
