# capture

A preview of an output or a window. Outputs use `ext-image-copy-capture-v1`, with
`wlr-screencopy` as a fallback. Windows need `ext-image-copy-capture-v1` with its toplevel source.
Without the required protocols, or for a window with no capture ID, it draws nothing and warns once per
target.

A rounded preview of the first screen at up to 30 frames per second:

```lua
local first_output = mantle.screens:map(function(screens)
    return screens[1] and screens[1].name or ""
end)

local preview = rect {
    width = 320,
    height = 180,
    radius = 8,
    clip = "rounded",
    background = "#000000",
    children = {
        capture { output = first_output, live = 30, fit = "contain", width = "fill", height = "fill" },
    },
}
```

[`mantle.screens`](../capabilities/index.md#renderer-members) lists the connected outputs by connector name.

Preview the focused window using its [`mantle.windows`](../capabilities/windows.md) ID:

```lua
local focused_window = mantle.windows:map(function(state)
    for _, entry in ipairs(state.windows) do
        if entry.focused then return entry.id end
    end
    return ""
end)

return capture { window = focused_window, live = 15, fit = "contain", width = 320, height = 180 }
```

Window capture reads the toplevel itself, including when another window covers it or its workspace
is hidden. It does not crop an output. Pass the ID unchanged; names and titles are not identifiers.

| Compositor | Window capture |
| :--- | :--- |
| Hyprland | Yes, when it advertises the toplevel mapping and capture protocols |
| sway | From 1.12 |
| mango | From 0.17 |
| niri | From the release after 26.04 |
| labwc, river and others on the `wlr_foreign_toplevel` backend | No: nothing they report ties a window to its capture |

A `live` window preview keeps the app behind it drawing, hidden or not. On niri it also counts as a
screencast of that window: `is-window-cast-target` rules match it, and only `block-out-from
"screen-capture"` hides a window from it, not `"screencast"`. `live = false` is not a screencast.

### While the session is locked

From the moment this shell asks for the session lock until it ends, no window is captured, on the
`lock` surface or anywhere else. Every window picture goes, and the engine warns once. Previews start
again afterwards, except of a window that closed. No setting turns this off. Output capture is
unaffected.

## Properties

`capture` takes the [common properties](index.md#common-properties), plus:

<!-- Generated from renderer/src/layout/node/properties.rs by `just stubs`: edit the table there. -->
| Property | Type | Default | Behaviour |
| :--- | :--- | :--- | :--- |
| `output` | `string\|Bound` | `""` | Connector name, e.g. `"DP-1"`; `""` draws nothing. An unknown name draws nothing and warns once. Changing it starts a fresh capture |
| `window` | `string\|Bound` | `""` | A `mantle.windows` entry's `id`; `""` draws nothing. Needs a compositor that captures windows. Cannot combine with a nonempty `output` or `region`. A closed window clears its preview |
| `fit` | `"cover"\|"contain"\|"stretch"\|Bound` | `"cover"` | As on [`image`](image.md), without `"tile"` |
| `live` | `boolean\|number\|Bound` | `false` | `false`: capture on show, on each target change and when the captured window resizes. `true`: every frame, one in flight. A number: at most that many fps, `[0.001, 1000]`. Hiding the node or unmapping its surface drops the capture; showing starts a fresh one |
| `region` | `Rect\|Bound`, `[0, 8192]` | The whole output | Part of the output in its logical px, placed by `fit` as the whole frame. Every key is required and in that range; the size is non-zero |
| `paint_cursor` | `boolean\|Bound` | `false` | Include the pointer in the frame |
<!-- End of the generated table. -->

It has no intrinsic size: without `width` and `height` it draws nothing. A hidden node or unmapped
surface drops its capture and starts a fresh one when it shows again. A live capture gets a new
frame only when its source changes, and none at `opacity = 0`. A resized source renegotiates its buffers and keeps going.
A stopped live output session keeps its last frame and restarts when its frame-rate cap allows,
even without a repaint. A completed one-shot keeps its frame, except that a window's is taken again
at each resize, so the preview keeps the window's shape. A live output capture the
compositor refuses, as while the screen is off, asks again every second. Any other failed output
capture retries when the output list changes. A failed or closed window capture clears or stops its preview
and remains stopped until the target changes or the node hides and shows again. An unrelated
output change cannot revive a closed window's ID. A one-shot captures the current frame; use
`live` to follow opening animations.

Each capture shows a picture averaged down to its size on screen, so small text stays legible. It also
keeps one full-size buffer, which it reads again when the node changes size, a `live = false` still
included. When a live capture of a source that is not changing grows, its picture stretches for at least
50 ms before a sharp one replaces it. A capture shown at half its source's area or more draws the frame
itself from two buffers. Nothing limits how many captures show at once, and each frees its memory when it
hides.

A `region` prefers `wlr-screencopy`, which crops at the source. Through `ext-image-copy-capture-v1`
the engine crops instead. On a rotated or flipped output, ext draws upright. `wlr-screencopy` names no
transform: a quarter-turned buffer, flipped or not, draws upright, since its shape shows which way
the compositor sent it. A square region, a buffer turned 180 degrees, and one only flipped keep their
shape, so they draw as the compositor sends it.

## How do I…

| Task | Answer |
| :--- | :--- |
| Preview a monitor | The first example above |
| Preview a window | `window = entry.id` from `mantle.windows` |
| Preview every monitor | A [`list`](list.md) over `mantle.screens`, `key` = the screen's `name`, one `capture` per item |
| Show a part of the screen | `region = { x = 0, y = 0, width = 960, height = 540 }` |
| Keep CPU low | Leave `live = false` for a still, or cap it: `live = 10` |
| Include the mouse pointer | `paint_cursor = true` |
| Round the corners | Wrap it in a `rect` with `radius` and `clip = "rounded"`, as above |

## Gotchas

| Trap | Fix |
| :--- | :--- |
| Nothing draws | Give it a size; check `output` against `mantle.screens` names; check `mantle log` for a missing-protocol warning |
| The preview is frozen | `live` is `false`, which ignores changes inside the window or output. Set `true` or a frame rate |
| Nothing draws, and the log says the compositor offers no format it can read | It offers neither a dma-buf nor an `XRGB8888`, `ARGB8888` or `BGR888` shared-memory buffer. Run the compositor on another renderer, such as `WLR_RENDERER=vulkan` on sway |
| `live = 0` is refused | Use `false` for a single frame |
| An output turned 180 degrees or only flipped, or a square `region` on a turned output, draws upside down, mirrored or sideways | The compositor sends `wlr-screencopy` buffers untransformed (niri, Pinnacle). Without `region` the engine uses `ext-image-copy-capture-v1` where offered, which reports the transform |
| `region = { width = 100, height = 100 }` is refused | All four keys are required |
| `window` and `output` are both set | Only one may be nonempty; `region` is output-only |

See also: [image](image.md), [surfaces](../surfaces/index.md).

Source: [vocabulary](../../renderer/src/layout/node/properties.rs), [content parsers](../../renderer/src/layout/node/content.rs),
[capture](../../renderer/src/wayland/capture/mod.rs).
