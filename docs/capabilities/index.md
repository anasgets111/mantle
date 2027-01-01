# Capabilities

`mantle.<name>` reads one slice of the system (audio, network, battery, workspaces and the rest) as
a read-only signal, and its action methods ask its backend to act. This page holds the rules every
capability shares; each capability's page holds its state, actions and backend.

```lua
local function default_sink(audio)
    for _, sink in ipairs(audio and audio.sinks or {}) do
        if sink.active then
            return sink
        end
    end
end

return text {
    on_click = function()
        local sink = default_sink(mantle.audio:get())
        if sink then
            mantle.audio:toggle_mute(sink.id)
        end
    end,
    on_wheel = function(_, steps, _, scroll)
        if scroll.inverted then steps = -steps end -- natural scrolling: follow the hand
        local sink = default_sink(mantle.audio:get())
        if sink and sink.volume then
            mantle.audio:set_volume(sink.id, sink.volume + steps * 5) -- percent, clamped to [0, 150]
        end
    end,
    content = mantle.audio:map(function(audio)
        local sink = default_sink(audio)
        if sink == nil or sink.volume == nil then
            return "--" -- no volume without a default sink
        end
        return sink.muted and "muted" or string.format("%d%%", math.floor(sink.volume + 0.5))
    end, "--"),
}
```

## Reading and acting

A capability is a [signal](../guide/signals.md) the backend writes: pass it, or a `:map` of it, to
a property and the property stays live. Each push replaces the whole snapshot.

| Member | Contract |
| :--- | :--- |
| `:get()` | The last pushed snapshot; `nil` before the first |
| `:map(fn, before?)` | Derived signal. `fn` never sees the pre-push `nil`: until the first push the signal holds `before` (default `nil`, the property's default). `computed` skips `fn` the same way; see [Capabilities before their first push](../guide/signals.md#capabilities-before-their-first-push) |
| `:on_change(fn)` | `fn(current, previous)` once per push, after it lands; `previous` is `nil` on the first. Runs under the [Lua CPU budget](../guide/runtime.md#limits-and-budgets) and may call actions, `process.run` or write state. A raise logs a warning and the next handler still runs. Every evaluation clears them before `shell.lua` registers its own; one that fails puts them back |
| `:<action>(...)` | One method per action on the capability's page, e.g. `mantle.audio:set_volume(sink.id, 50)`. Queues one command and returns nothing. Read the state it changes for the outcome. Call it with `:`; a `.` call raises |

There is no `:set` on the state; `mantle.brightness:set` and `mantle.storage:set` are actions. `mantle.idle` has no actions; it takes [methods](idle.md#methods) instead.

### Lifecycle

| Stage | What happens |
| :--- | :--- |
| First read of `mantle.<name>` | The Supervisor starts that backend, once |
| Before the first push | Every read is `nil`. A missing backend may keep it `nil` for good |
| Running | A started backend runs for the Supervisor's lifetime. Its state survives reloads and Renderer replacement: a new generation gets every last snapshot replayed ([hydration](../glossary.md#capabilities)) |
| Shared readers | `audio`, `audio_levels` and `privacy` share one PipeWire thread; `network` and `network_profiles` share one NetworkManager connection; `workspaces`, `windows` and, on niri, `privacy` share one compositor reader. Whichever is read first starts it |
| Buses | One system-bus connection for all; a capability that needs the session bus opens its own. Every D-Bus method call times out after 25 s |
| Pushes | On backend events. `clock`, `sysinfo`, `updates`, notification expiry, mpris's position recheck and the `brightness` fallback also run timers |
| Renderer replaced | The departed generation's Bluetooth discovery stops, its pending Wi-Fi prompt is cancelled, its `folders` watches, idle thresholds and inhibits are dropped, and its `process.run` children are reaped ([processes](../guide/processes.md#processrun)). An in-place reload keeps the generation |
| Missing backend | Logged; the capability goes inert or stays `nil`. Each page's Backend section says which. `audio` keeps retrying PipeWire. `network` retries later: a failed NetworkManager connection is rebuilt on the next start, which each new generation sends |
| Built at boot | `lock`, so the session can relock after a Renderer dies. The `polkit` controller also exists at boot, but its agent registers on the first read of `mantle.polkit` or a `secure_submit` naming it |
| Unknown name | `mantle.audioo` is plain `nil`, so the `:get()` after it raises on that line |

### Actions

Arguments are positional, in the order each page's Actions table lists them, and JSON-shaped:
numbers, strings, booleans and tables. The Renderer checks the name, type and count of each
argument before sending; the Supervisor checks what needs its live state, such as whether an ID
still exists.

| Mistake | Result |
| :--- | :--- |
| A state field read off the capability (`mantle.audio.sinks`) | Raises at the read: ``did you mean `mantle.audio:get().sinks`?`` |
| A misspelled action (`mantle.audio:set_volum(1)`) | Raises at the read: ``did you mean `mantle.audio:set_volume(...)`?`` |
| Any other unknown name | Raises at the read, listing the actions the capability takes |
| Any other method but `get`, `map` and `on_change` on `appearance`, `audio_levels`, `network_profiles`, `privacy` or `secrets` | Raises: they have no actions |
| A function or userdata argument | Raises at the call, naming its slot |
| Wrong type, range or argument count | Raises at the call: `mantle.audio:set_volume: bad argument #2: expected a number, got string`, or `mantle.audio:set_volume: expects 2 arguments, got 3` |
| A value the type rules out | Raises at the call: an empty name, a relative `folders:watch` path, a negative `hold_expiry` |
| A float where an `integer` goes | Raises: `5.0` is refused, `5` works. `math.floor(x + 0.5)` returns an integer |
| Arguments to an action that takes none | Raises: `mantle.network:scan(1)` is refused |
| An ID, profile or MAC the Supervisor does not know | Does not raise: logged (`mantle log`) or ignored, as the capability's page says |

A trailing `nil` counts as omitted, so an optional last argument can be passed as `nil`.

| Convention | Rule |
| :--- | :--- |
| Targets | Pass the ID from the snapshot (`sinks[].id`, `feed[].id`, `players[].id`, `windows[].id`). IDs are opaque: compare them, never build them |
| Levels | Percent, `100` for full: brightness and battery read `0` to `100`; setters cap output volume at `150` and input and app volume at `100` |
| Indices | Zero-based, except `move_to_index`, which counts from 1 |

[`lua-meta/mantle.lua`](../../lua-meta/mantle.lua) is generated from the same Rust types as the
pages. On the LuaLS library path, `mantle.audio:get().` completes fields and
`mantle.audio:` offers every action, and a wrong argument type is a warning.

## Capability list

| Name | What it gives you | Note |
| :--- | :--- | :--- |
| [`android_connect`](android_connect.md) | Android device synchronization through KDE Connect | No devices until daemon runs |
| [`appearance`](appearance.md) | Dark mode, accent colour, contrast and reduced motion from the desktop portal | Defaults without a portal |
| [`applications`](applications.md) | Desktop entries, window `app_id` index, launching | |
| [`audio`](audio.md) | Output and input volume and mute, devices, per-app streams, Bluetooth codecs | |
| [`audio_levels`](audio_levels.md) | Peak levels of chosen sinks and sources, for VU meters | `nil` before the first `audio:set_level_meters` this session |
| [`battery`](battery.md) | Charge, state, time estimates | Check `present` first |
| [`bluetooth`](bluetooth.md) | Adapter power, devices, discovery, pairing prompts | |
| [`brightness`](brightness.md) | Screen backlight percentage | `nil` without a backlight |
| [`folders`](folders.md) | Listings of watched folders | Lists nothing until `watch` |
| [`greeter`](greeter.md) | A greetd login: prompts, installed sessions, starting one | Inert unless greetd started Mantle |
| [`idle`](idle.md) | Who holds the session awake; idle thresholds and inhibits | Methods, not actions |
| [`keyboard`](keyboard.md) | Active layout, lock keys, keyboard backlight | `active_layout` is empty until the compositor reports one |
| [`lock`](lock.md) | Lock held, authentication progress, last failure | No `unlock`: only a correct password unlocks |
| [`mpris`](mpris.md) | Media players, metadata, position | |
| [`network`](network.md) | Connectivity, Wi-Fi scan, join progress | Secured joins take the key through `secure_submit` |
| [`network_profiles`](network_profiles.md) | Saved NetworkManager profiles with IP and DNS settings | Edited through `network`'s `_profile` actions |
| [`notifications`](notifications.md) | The newest 200 notifications, do-not-disturb | Mantle is the notification daemon |
| [`outputs`](outputs.md) | Screens, disabled ones included: mode, scale, on or off, power | A change reverts after 15 s unless kept |
| [`polkit`](polkit.md) | The pending authentication request | Mantle is the polkit agent; the password goes through `secure_submit` |
| [`power`](power.md) | Power profiles, on battery, power draw | |
| [`privacy`](privacy.md) | Apps using the camera, microphone or screen capture | |
| [`processes`](processes.md) | Programs declared with `session_process` | Use [`session_process`](../guide/processes.md#session_process), not its actions |
| [`radio`](radio.md) | rfkill soft and hard blocks per radio kind; airplane mode | `nil` without `/dev/rfkill` |
| [`secrets`](secrets.md) | Status of named Secret Service writes | Values go through `secure_submit`, never Lua |
| [`storage`](storage.md) | Each `persistent_table` file | Use [`persistent_table`](../guide/scripting.md#persistent_table), not its actions |
| [`sysinfo`](sysinfo.md) | CPU, memory, swap, temperatures, disks, GPU, network throughput | `nil` until `configure` |
| [`clock`](clock.md) | Wall and monotonic clocks, once a second | |
| [`tray`](tray.md) | Tray items, artwork, menus | Mantle hosts the StatusNotifierWatcher |
| [`updates`](updates.md) | Pending packages, install progress, reboot needed | No schedule until `configure` |
| [`windows`](windows.md) | Every toplevel: title, app ID, workspace, output, state | |
| [`workspaces`](workspaces.md) | Per-output workspaces, specials, focused window | niri, Hyprland, sway or mango only |

### Renderer members

Five members come from the Renderer, not a backend, so they are never `nil` and start nothing.

| Member | Kind | Contract |
| :--- | :--- | :--- |
| `mantle.screens` | Signal | Connected outputs, one [`Screen`](#screen) each. Starts as `{}`, so a loop runs zero times before the first output arrives. An output with no known size is left out |
| `mantle.rescue` | Signal | `{ is_rescue, error_log }`. `is_rescue` turns `true` when an evaluation raises, a scene fails to apply, a live update fails, a reload renames the lock surface while locked, or the session lock is refused or torn down; `error_log` holds the reason, ready to draw. The next reload that applies clears it, and so does a later pass after a failed startup apply or live update |
| `mantle.version` | Plain table | `{ major, minor, patch }` integers, for guarding newer API |
| `mantle.config_dir` | Plain string | Directory `shell.lua` was loaded from, for naming files shipped beside it |
| `mantle.pid` | Plain integer | The Supervisor's pid, as `mantle list` shows it. `mantle stop --pid` with it ends this shell |

#### `Screen`

| Field | Type | Meaning |
| :--- | :--- | :--- |
| `name` | `string` | Connector name, e.g. `"eDP-1"`, as a panel's `output` takes it; `"output-N"` below `wl_output` v4 |
| `x` | `integer` | Left edge in compositor space: `xdg_output`'s logical position, else `wl_output`'s |
| `y` | `integer` | Top edge, on the same terms as `x` |
| `width` | `integer` | Logical pixels, already divided by scale; the mode's pixels when no logical size is known |
| `height` | `integer` | Logical pixels, on the same terms as `width` |
| `scale` | `integer` | Integer scale factor, e.g. `2` on HiDPI |
| `fractional_scale` | `number` | Real scale, e.g. `1.5`: mode width over logical width; `scale` without both |
| `refresh` | `number` | Refresh rate in Hz; `0` without a current mode, e.g. a virtual output |
| `orientation` | `Orientation` | The `wl_output` transform |
| `model` | `string` | Monitor model, e.g. `"DELL U2720Q"`; stable across connector renames. Empty when unadvertised |
| `description?` | `string` | The compositor's human label; format varies (Hyprland's has the serial). Absent below `wl_output` v4 |

#### `Orientation`

| Value | Meaning |
| :--- | :--- |
| `"normal"` | No transform |
| `"90"`, `"180"`, `"270"` | Rotated that many degrees counter-clockwise |
| `"flipped"` | Mirrored around a vertical axis, no rotation |
| `"flipped_90"`, `"flipped_180"`, `"flipped_270"` | Mirrored, then rotated that many degrees counter-clockwise |

## How do I…

| Task | Answer |
| :--- | :--- |
| Show a value that may not have arrived yet | Pass `before` to `:map`, shown until the first push: [battery label](battery.md#how-do-i) |
| Change volume or brightness with the wheel | `on_wheel` plus `:get()` and an action, as in the example above; [brightness](brightness.md) |
| Show an OSD when volume changes | `:on_change` writing state: [Volume OSD](../cookbook/volume-osd.md) |
| Show a clock | `os.date` over `mantle.clock.time`: [clock](clock.md) |
| Give each monitor its own bar and workspaces | A function `child` gets the connector name; match it in `workspaces.outputs`: [workspaces](workspaces.md) |
| Show CPU and memory use | `configure` once at top level, then map: [sysinfo](sysinfo.md) |
| Name or iconify the focused app | `workspaces.active_client.app_id` through `applications.by_app_id`: [applications](applications.md) |
| Play or pause whatever is playing | `control` on the `id` of the player whose `play_state` is `"playing"`: [mpris](mpris.md) |
| Show a microphone or camera indicator | [privacy](privacy.md) |
| Keep the screen awake (caffeine) | [idle](idle.md#how-do-i) |
| Know whether an action worked | Watch the state it changes: [a failed Wi-Fi join](network.md#how-do-i) |

## Gotchas

| Trap | Fix |
| :--- | :--- |
| `attempt to index a nil value` in a `:map` at startup | The source is a derived signal still holding `nil`; `:map` on a capability never passes it. Give that signal a `before`, or guard it |
| An optional field is `nil` | A JSON `null` arrives as an absent key. Fields marked `?` need their own guard (a sink's `volume` before its first report) |
| `local ok = mantle.audio:set_volume(...)` is always `nil` | Bind the state the action changes; read `mantle log` for refused commands |
| An action raises `bad argument #N: expected ...` or `expects N arguments, got M` | Wrong argument type or count, often a float where an `integer` goes (`keyboard:switch_layout(1.0)`) |
| An action silently does nothing | Its target is stale or unknown to the Supervisor, such as a closed window's ID. Check `mantle log` |
| `on_change` fires at startup with `previous == nil` | That push is learned state, not a change; return early. A replacement Renderer gets every snapshot replayed the same way. An in-place reload keeps the last value, so its next push has a real `previous` |
| `on_change` fires with nothing visibly changed | Every push carries the whole snapshot. Compare the fields you care about |

See also: [signals](../guide/signals.md) for `:map`, `computed` and named state;
[input](../guide/input.md) for click and wheel handlers; [installation](../guide/installation.md#requirements)
for what each backend needs.

Source: [namespace](../../renderer/src/lua/namespace.rs), [capability](../../renderer/src/lua/capability.rs),
[idle](../../renderer/src/lua/idle.rs), [screens](../../renderer/src/wayland/output.rs),
[lazy start and dispatch](../../supervisor/src/capabilities/lifecycle.rs),
[argument decoding](../../shared/src/action/mod.rs), [action types](../../shared/src/action/catalog.rs),
payload types under [`shared/src/state/`](../../shared/src/state/).
