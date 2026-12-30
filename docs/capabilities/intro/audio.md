```lua
list {
    items = mantle.audio:map(function(audio)
        return audio.sinks
    end),
    key = function(sink) return tostring(sink.id) end,
    each = function(sink)
        return rect {
            padding = 6,
            background = sink.active and "#45475A" or "#1E1E2E",
            on_click = function() mantle.audio:set_default_sink(sink.id) end,
            children = { text { content = sink.name } },
        }
    end,
}
```

<!-- reference -->

## Backend

PipeWire's native API, on one thread shared with [`privacy`](privacy.md#backend).

| PipeWire object | Feeds |
| :--- | :--- |
| `Audio/Sink`, `Audio/Source` nodes and the `default` metadata's `default.audio.sink`/`source` | `sinks`, `sources`, their `active`, `channels`, `volume`, `muted` and `balance`; `card` is the node's `device.id` |
| `default.configured.audio.sink`/`source` in the `default` metadata | Written with `default.audio.sink`/`source` by `set_default_sink`/`set_default_source`, as `wpctl set-default` does. WirePlumber saves this key and picks the default from it on every rescan, so the choice survives a volume change or a re-plug; `default.audio.*` alone is overwritten by the next rescan |
| `Stream/Output/Audio`, `Stream/Input/Audio` nodes | `apps`, minus the streams its field lists |
| `Client` globals | an app's `pid` and `binary` when its stream names none, as for `mpv --ao=pipewire` |
| `Link` globals | an app's `target`: the sink or source its links reach |
| `target.object` in the `default` metadata, keyed by the stream's id | An app's `pinned_to`: the sink or source whose `node.name` or `object.serial` it names, `nil` when unset or when it names no current device of the stream's direction. `set_app_target` writes the device's `node.name` there, how WirePlumber moves a stream, then its id in `target.node`, from which WirePlumber saves the choice for the app; `nil` deletes both. A stream that reconnects goes back to the saved device, unless `node.stream.restore-target` is off: WirePlumber writes `target.object` back, so it shows as `pinned_to`, as does a choice made through another mixer |
| ALSA and `bluez_card.*` devices and their profiles | `cards`; a BlueZ card's `mac` comes from its name, a profile's `codec` from its name, else its English description |
| Each ALSA and BlueZ device's `EnumRoute` | `cards[].ports`; `set_port` writes a `Route` on the profile device a sink or source of the active profile uses, so a port outside the active profile is dropped |
| `support.null-audio-sink` adapters and one `pipewire -c` child | `set_virtual_devices`: a null sink is an `adapter` the mixer creates on its own connection, so it goes with the Supervisor. Every other kind is a module in one child `pipewire`, whose conf the Supervisor writes under `$XDG_RUNTIME_DIR` and removes on exit. It starts the child once the mixer has its first snapshot from PipeWire, since one started before PipeWire runs with no modules. It restarts the child with backoff when it exits, and once each time the mixer reconnects to a restarted PipeWire, which the child outlives with no modules; the child dies with the Supervisor. A module that fails to load is skipped, with PipeWire's warning on the Supervisor's stderr, and the others still load |
| A capture stream per id `set_level_meters` names | [`audio_levels`](audio_levels.md), pushed apart from this state |
| Each ALSA and BlueZ device's active `Route` | `port`, and a hardware sink's or source's volume, mute and balance, Bluetooth microphones included. The node's `Props` only mirror the `Route`: they are read until it arrives, and a write before then is dropped. A virtual device, or one on a card's Pro Audio profile, has no `Route` and uses its node's `Props` |

The first push waits until PipeWire has reported every object and its volume, so a machine with no
audio hardware still gets one push of empty lists. An unreachable PipeWire is logged and `audio`
stays `nil` until it comes up. A lost connection pushes empty lists, the same as no hardware. Either
way the Supervisor retries after 1 s, doubling to every 30 s, and the first push after it reconnects
is a full one.

Writes are not optimistic: state changes when PipeWire reports the new value. An action with no
target (a stale `id`, or a volume write or mute toggle before that device's first report) is dropped
with a `debug` log. Volume, mute and balance writes go to the device named, which need not be the
default.

## How do I…

### Change volume on the scroll wheel, mute on middle click

A handler reads with `:get()`: it needs the value now, not a binding ([input](../guide/input.md)).
The default output is the `active` entry of `sinks`.

```lua
local function default_sink(audio)
    for _, sink in ipairs(audio and audio.sinks or {}) do
        if sink.active then
            return sink
        end
    end
end

return rect {
    on_wheel = function(_, steps, _, scroll)
        if scroll.inverted then steps = -steps end -- natural scrolling: follow the hand
        local sink = default_sink(mantle.audio:get())
        if sink == nil or sink.volume == nil then
            return
        end
        mantle.audio:set_volume(sink.id, math.min(100, sink.volume + steps * 5))
    end,
    on_click = function(_, which)
        local sink = default_sink(mantle.audio:get())
        if which == "middle" and sink then
            mantle.audio:toggle_mute(sink.id)
        end
    end,
    children = {
        text {
            content = mantle.audio:map(function(audio)
                local sink = default_sink(audio)
                if sink == nil or sink.volume == nil then
                    return "--"
                end
                return sink.muted and "muted" or string.format("%d%%", math.floor(sink.volume + 0.5))
            end, "--"),
        },
    },
}
```

### Show an OSD when volume changes

`on_change` writes [named state](../guide/signals.md#named-state) that a panel binds, and
[`pulse`](../guide/signals.md#pulse-mark-a-change) shows the panel for two seconds after each change:

```lua
local osd = state("osd", { text = "", n = 0 }) -- `n` makes each write a change, even with the same text

local function default_sink(audio)
    for _, sink in ipairs(audio.sinks) do
        if sink.active then
            return sink
        end
    end
end

mantle.audio:on_change(function(audio, previous)
    local sink, before = default_sink(audio), previous and default_sink(previous)
    if before == nil or sink == nil or sink.id ~= before.id or before.volume == nil or sink.volume == nil then
        return -- the first push, or a new default, is learned state, not a change
    end
    if sink.volume == before.volume and sink.muted == before.muted then
        return
    end
    local text = sink.muted and "Muted" or string.format("Volume %d%%", math.floor(sink.volume + 0.5))
    osd:set({ text = text, n = osd:get().n + 1 })
end)

return panel {
    id = "osd",
    layer = "overlay",
    anchor = { bottom = true },
    margin = { bottom = 80 },
    visible = pulse(osd, 2000),
    padding = 12,
    radius = 12,
    background = "#1E1E2ECC",
    child = text { content = osd:map(function(entry) return entry.text end), font_size = 16 },
}
```

See also: [Volume OSD](../cookbook/volume-osd.md) recipe.

### Add a virtual sink or an echo-cancelled microphone

Declare the whole list once; each device shows up in `sinks` or `sources` like a hardware one, and
`args` passes PipeWire's own module arguments through:

```lua
mantle.audio:set_virtual_devices({
    { kind = "null_sink", name = "stream_mix", description = "Stream mix" },
    { kind = "echo_cancel", name = "mic_aec", description = "Microphone (echo cancelled)" },
})
```
