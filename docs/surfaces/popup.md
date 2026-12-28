# popup

An `xdg_popup` on a shown `panel`, `window` or `popup`: a dropdown, context menu or tooltip. The
compositor places it against a rectangle in the parent, keeps it on screen and, with a
[grab](#grab), dismisses it on an outside click, which a second panel cannot do. A hidden popup has
no Wayland object. Rules every role shares are in [surfaces](index.md).

<!-- shot-alt: A session menu hanging beneath the power button at the left of a top bar: Lock, Log out, Restart and a pink Power off, each with its icon. -->
```lua,shot
local menu_open = state("menu_open", false)
local menu_anchor = state("menu_anchor", { x = 0, y = 0, width = 1, height = 1 })

local function item(icon_name, label, color)
    return row {
        width = "fill",
        padding = 8,
        spacing = 10,
        radius = 6,
        children = {
            icon { name = icon_name, size = 16, foreground = color, align_v = "center" },
            text { content = label, foreground = color, align_v = "center" },
        },
    }
end

local bar = panel {
    id = "bar",
    layer = "top",
    anchor = { top = true, left = true, right = true },
    width = "fill",
    height = 32,
    exclusive_zone = true,
    child = row {
        width = "fill", height = "fill", background = "#1e1e2e",
        children = {
            rect {
                padding = 8,
                on_click = function(rect)
                    menu_anchor:set(rect)
                    menu_open:set(not menu_open:get())
                end,
                children = { icon { name = "system-shutdown-symbolic", size = 16, foreground = "#f38ba8" } },
            },
        },
    },
}

local menu = popup {
    id = "menu",
    parent = "bar",
    anchor_rect = menu_anchor,
    anchor = "bottom",
    gravity = "bottom_right",
    offset = { x = 4, y = 4 },
    visible = menu_open,
    on_dismiss = function() menu_open:set(false) end,
    child = column {
        width = 170, padding = 4, radius = 10, background = "#1e1e2e",
        border_width = 1, border_color = "#45475a",
        children = {
            item("system-lock-screen-symbolic", "Lock", "#cdd6f4"),
            item("system-log-out-symbolic", "Log out", "#cdd6f4"),
            item("system-reboot-symbolic", "Restart", "#cdd6f4"),
            item("system-shutdown-symbolic", "Power off", "#f38ba8"),
        },
    },
}

return { bar, menu }
```

A dropdown under a bar button. `on_click`'s `rect` is the button in its surface's coordinates,
which is what `anchor_rect` takes ([pointer input](../guide/input.md#pointer)). An outside click
dismisses it and `on_dismiss` clears the state.

## Properties

Beyond the [shared properties](index.md#properties-every-role-takes). Every field but `id`, `parent`,
`on_dismiss`, `on_escape` and `reset_on_close` takes a signal.

<!-- Generated from renderer/src/layout/node/properties.rs by `just stubs`: edit the table there. -->
| Property | Type | Default | Behaviour |
| :--- | :--- | :--- | :--- |
| `id` | `string` | Required | The surface's identity across reloads, unique among surfaces. A `panel`'s or `lock`'s per-output instances are `"{id}@{output}"`; `output = "active"` keeps the bare `id` |
| `parent` | `string` | Required | The `id` of a shown `panel`, `window` or `popup`; hiding the parent closes this popup. On a per-output panel it opens on the clicked instance, else the first. A change applies at the next open; a `lock` cannot be a parent |
| `anchor_rect` | `{ x?: number, y?: number, width: number, height: number }\|Bound` | Required | In the parent's surface coordinates; `width`/`height` in `(0, 8192]`, `x`/`y` default `0`. Usually the rect `on_click` passes |
| `anchor` | `"top"\|"bottom"\|"left"\|"right"\|"top_left"\|"top_right"\|"bottom_left"\|"bottom_right"\|"center"\|Bound` | `"center"` | The point on `anchor_rect` the popup hangs from |
| `gravity` | `"top"\|"bottom"\|"left"\|"right"\|"top_left"\|"top_right"\|"bottom_left"\|"bottom_right"\|"center"\|Bound` | `"center"` | The direction it extends from that point: `"bottom"` hangs it below, `"bottom_right"` below and to the right |
| `constraint_adjustment` | `("slide_x"\|"slide_y"\|"flip_x"\|"flip_y"\|"resize_x"\|"resize_y")[]\|Bound` | `{ "flip_y", "slide_x" }` | How the compositor may keep it on screen; `{}` for none, order is ignored |
| `offset` | `{ x?: number, y?: number }\|Bound` | `{ x = 0, y = 0 }` | Pixel nudge after `anchor` and `gravity`; an absent axis is `0`, negative moves up or left |
| `width` | `number\|Bound` | Content | Pixels in `(0, 8192]`; no `"fill"` or `%`. Omitted sizes to the content, bounded by the parent panel's output (the first output if unknown) and the root's `max_width`/`max_height`; an open popup follows it through `xdg_popup.reposition` (xdg-shell v3+) |
| `height` | `number\|Bound` | Content | As `width`; each axis is independent |
| `grab` | `boolean\|Bound` | `true` | Takes an input grab so an outside click dismisses it ([grab](#grab)). `false` for a tooltip |
| `on_dismiss` | `fun()` | None | Closed by a click outside it (on another app or another shell surface), a denied grab, its parent going away, or the end of a drag out of a popup with a `grab`; not called when the config hides it. Set `visible = false` here, or it reopens on the next click |
| `visible` | `boolean\|Bound` | `true` | Opens and closes the popup; state and `id` survive |
| `on_escape` | `fun()` | None | Escape pressed while this surface or a popup under it has the keyboard and no focused field took it: a field with text to clear or an `on_cancel` keeps its own Escape. Once per press; the innermost shown popup declaring it wins, with no order promised among sibling popups. Never on a surface without `keyboard_interactivity` |
| `reset_on_close` | `(StateSignal<any>\|ScrollSignal)[]` | `{}` | `state` and `scroll` handles written back when the surface stops being shown: a state to its `initial`, a scroll to the top ([reset on close](index.md#reset-on-close)) |
| `child` | `Node\|Bound` | None | The one root node; a function `child` is refused |
<!-- End of the generated table. -->

## Placement

While a popup is open, a change to its measured size or to any positioner field moves it through
`xdg_popup.reposition`. Below `xdg_popup` version 3 it keeps the size and place it opened at until
it closes, and logs a warning.

## Grab

A grab needs a mouse button press or release on one of the shell's surfaces in the same
turn, so open a grabbing popup from `on_click`. Without one the popup stays closed and a warning
is logged. A compositor that denies the grab dismisses the popup, and `on_dismiss` runs.

A seat holds one chain of grabbing popups. Opening a grabbing popup while another is shown, such
as a second panel opened from a click on the bar or one still `visible` through an exit fade,
first dismisses every grabbing popup that is not its parent or an ancestor, as an outside click
would: each one's `on_dismiss` runs, deepest first.

A press on another of the shell's surfaces, such as the bar, a full-screen modal or the desktop,
dismisses the same way: every grabbing popup that is not that surface or one of its ancestors
closes, so a press on a menu closes its open submenu. The compositor does not: niri leaves the popup
open for a press on any of the shell's surfaces, Hyprland for one on its parent. The press still
reaches its target after `on_dismiss`, so one click on another panel's button switches panels. A
press inside a dismissed popup's `anchor_rect` on its parent goes no further: that is the button
that opened it, and its `on_click` would open the popup again.

## Dismissal

A compositor dismissal destroys the popup but leaves your `visible` signal `true`. The engine
latches it shut until the next pointer press or release on the shell, then opens it again. Clear
your state in `on_dismiss`, as the example at the top does.

Hiding or dismissing a popup also closes the popups open under it and latches them the same way,
so each one whose `visible` stays true reopens on the next press.

## How do I…

| Task | Answer |
| :--- | :--- |
| Show a dropdown under a bar button | The example at the top |
| Open a submenu from a menu | [Nested menus](#nested-menus) |
| Show a tooltip on hover | [Tooltip](#tooltip) |
| Anchor to a node without clicking or hovering it | [Anchor to a node's geometry](#anchor-to-a-nodes-geometry) |
| Open a context menu on right click | `on_click = function(rect, which) if which == "right" then ... end end` ([pointer](../guide/input.md#pointer)) |
| Fade it out before it closes | Keep `visible` true with `delay` while the child's `opacity` animates ([delay](../guide/signals.md#delay-hold-a-value)) |
| Open it from a keybind | `grab = false`, since a keybind is no pointer press; it then stays until the config hides it |
| Keep it on screen near an edge | `constraint_adjustment = { "flip_x", "flip_y", "slide_x", "slide_y" }` |
| Give it a fixed size | `width` and `height` in px |
| Open it from a window | `parent = "<window id>"` |

### Nested menus

A popup can parent another popup. The submenu hangs off the right edge of the clicked row and flips
left near the screen edge:

```lua
local sub_open = state("sub_open", false)
local sub_anchor = state("sub_anchor", { x = 0, y = 0, width = 1, height = 1 })

local power_row = rect {
    padding = 4,
    on_click = function(rect)
        sub_anchor:set(rect)
        sub_open:set(true)
    end,
    children = { text { content = "Power ›" } },
}

local submenu = popup {
    id = "power_menu",
    parent = "menu",
    anchor_rect = sub_anchor,
    anchor = "top_right",
    gravity = "bottom_right",
    constraint_adjustment = { "flip_x", "slide_y" },
    visible = sub_open,
    on_dismiss = function() sub_open:set(false) end,
    background = "#1e1e2e", padding = 8,
    child = column { spacing = 4, children = { text { content = "Suspend" }, text { content = "Reboot" } } },
}

return { submenu }
```

`power_row` goes inside the `menu` popup. `on_click`'s rect is in the menu's own coordinates, which
is what a child popup's `anchor_rect` expects. Set `sub_open` to `false` wherever the menu closes
(its `on_dismiss` included), or the submenu reopens on the next click.

### Tooltip

A hover opens no grab, so `grab = false`. [`hover_rect`](../guide/input.md#hover) tracks the
hovered node and is 1×1 before the first hover, which keeps `anchor_rect` valid:

```lua
local clock = text { content = "12:30", padding = 8, hover = hover("clock") }

local tooltip = popup {
    id = "clock_tooltip",
    parent = "bar",
    anchor_rect = hover_rect("clock"),
    anchor = "bottom",
    gravity = "bottom",
    offset = { y = 4 },
    grab = false,
    visible = hover("clock"),
    background = "#1e1e2e", radius = 6, padding = 6,
    child = text { content = "Thursday, 24 September" },
}

return { tooltip }
```

`clock` goes inside the `bar` panel.

### Anchor to a node's geometry

Bind [`geometry`](../guide/signals.md#geometry-read-a-nodes-laid-out-rect). It reads zero before
the first layout, so map it to a 1×1 fallback. With no click to open it, it needs `grab = false`:

```lua
local battery = text { content = "87%", padding = 8, geometry = geometry("battery") }

local details = popup {
    id = "battery_details",
    parent = "bar",
    anchor_rect = geometry("battery"):map(function(rect)
        return rect.width > 0 and rect or { x = 0, y = 0, width = 1, height = 1 }
    end),
    anchor = "bottom",
    gravity = "bottom",
    grab = false,
    visible = state("battery_open", false),
    child = text { content = "2 h 10 min left" },
}

return { details }
```

For a popup opened by a click, use the `rect` that `on_click` passes, as in the example at the top. It
opens on the monitor clicked, while a `geometry` name shared by several monitors holds the first one's
rect.

## Gotchas

| Trap | Fix |
| :--- | :--- |
| `anchor_rect` with a zero `width` or `height` is refused (a `geometry` before first layout, a hand-built rect) | Fall back to `{ x = 0, y = 0, width = 1, height = 1 }` |
| A dropdown reopens on the next click after an outside click closed it | Set its `visible` state to `false` in `on_dismiss` |
| A popup that is `visible` at startup, or opened from a keybind, never opens | `grab = true` needs a click; open it from `on_click`, or set `grab = false` |
| A popup whose parent is hidden does not open | Show the parent first; the popup opens on the next pass |
| A submenu reopens after its menu closed | Clear the submenu's state wherever the menu closes, `on_dismiss` included |
| `width = "fill"` or `"50%"` is refused | px, or omit it to size to the content |
| `anchor_rect` from a click in a popup is placed wrong on the bar | A rect is in its own surface's coordinates; anchor a popup only to rects from its `parent` |
| An open tooltip does not grow with its text on an old compositor | `xdg_popup` below version 3 cannot reposition; it keeps its opening size until it closes |

See also: [surfaces](index.md), [panel](panel.md), [input](../guide/input.md),
[signals](../guide/signals.md).

Source: [popup spec](../../renderer/src/layout/node/toplevel.rs),
[popup](../../renderer/src/wayland/xdg_shell/popup.rs),
[instances](../../renderer/src/layout/instance.rs).
