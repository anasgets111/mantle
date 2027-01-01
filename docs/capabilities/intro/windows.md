```lua
list {
    items = mantle.windows:map(function(windows)
        return windows.windows
    end),
    key = function(window) return window.id end,
    each = function(window)
        return rect {
            on_click = function() mantle.windows:focus(window.id) end,
            children = {
                text { content = window.title, foreground = window.focused and "#89B4FA" or "#CDD6F4" },
            },
        }
    end,
}
```

<!-- reference -->

## Backend

niri, Hyprland, sway and mango share the `workspaces` reader; any other compositor needs
`zwlr_foreign_toplevel_manager_v1` ([backend table](workspaces.md#backend)).

| Backend | Reports | Writes |
| :--- | :--- | :--- |
| niri | `floating`, `column`, `tile`, `pid` | `focus`, `close`, `set_fullscreen`, `set_maximized`, `move_to_workspace`, `move_to_index`, `set_floating` |
| Hyprland | `floating`, `fullscreen`, `maximized`, `pid` | `focus`, `close`, `set_fullscreen`, `set_maximized`, `move_to_workspace`, `set_floating` |
| sway | `floating`, `fullscreen`, `pid` | `focus`, `close`, `set_fullscreen`, `move_to_workspace`, `set_floating` |
| mango | `floating`, `fullscreen`, `maximized`, `minimized`, `pid` | `focus`, `close`, `set_fullscreen`, `set_floating` |
| wlr foreign-toplevel | `fullscreen`, `maximized`, `minimized` | `focus`, `close`, `set_fullscreen`, `set_minimized`, `set_maximized` |

A mango window's `workspace_id` is its lowest tag on its output (`nil` on the special tag).

niri takes `set_fullscreen` and `set_maximized` from 26.12. It does not report either state, so a toggle
button has to remember which one it last asked for.

A flag a backend does not report is `nil`; an action it lacks is logged at debug level and dropped.
A window's `id` also feeds [`capture { window = id }`](../nodes/capture.md), except on wlr. On sway and
mango it is the compositor's own id, a colon, then the capture id, or `"12:"` for a window with none,
which cannot be previewed. `id:match("^%d+")` is what `swaymsg` and `mmsg` take.

## How do I…

### Draw niri's columns in order

`windows` lists a workspace's windows in the order they opened. Sort by `column`, then `tile`, for the
order niri lays them out in. Here a click floats a window, and a middle click moves its column to the
front:

```lua
list {
    direction = "horizontal",
    items = mantle.windows:map(function(state)
        local tiled = {}
        for _, window in ipairs(state.windows) do
            if window.column then tiled[#tiled + 1] = window end
        end
        table.sort(tiled, function(a, b)
            if a.workspace_id ~= b.workspace_id then
                return tonumber(a.workspace_id) < tonumber(b.workspace_id)
            end
            if a.column ~= b.column then return a.column < b.column end
            return a.tile < b.tile
        end)
        return tiled
    end),
    key = function(window) return window.id end,
    each = function(window)
        return rect {
            on_click = function(_, button)
                if button == "middle" then
                    mantle.windows:move_to_index(window.id, 1)
                else
                    mantle.windows:set_floating(window.id, true)
                end
            end,
            children = { text { content = window.app_id } },
        }
    end,
}
```

### Switch to the window used before

Sort by `focus_order`, which stays put while a launcher holds the keyboard and `focused` is `false` on
every window. The current window comes first and the one used before it second:

```lua
list {
    items = mantle.windows:map(function(state)
        local recent = table.move(state.windows, 1, #state.windows, 1, {})
        table.sort(recent, function(a, b) return a.focus_order < b.focus_order end)
        return recent
    end),
    key = function(window) return window.id end,
    each = function(window)
        return rect {
            on_click = function() mantle.windows:focus(window.id) end,
            children = { text { content = window.title } },
        }
    end,
}
```

## Gotchas

| Trap | Fix |
| :--- | :--- |
| `window.app_id` is a class on sway | Xwayland windows have no `app_id`; sway reports their X11 class instead |
| `if window.fullscreen == false` never matches on niri | The flag is `nil` there. Test truthiness, or branch on `source` |
| `move_to_index` takes focus on niri | niri moves only the focused column, so the window is focused first and stays focused, and its workspace becomes the active one. To go back, call `focus` with the window that had it |
| `move_to_index` raises on a position computed from a drag | `x // width + 1` is a float when `x` is, and a negative index raises too, as for [every integer argument](index.md). Pass `math.max(1, math.floor(x / width) + 1)` |
| `set_floating` ends fullscreen or maximized on mango | mango changes floating only by leaving that state. A window already floating or tiled as asked is left as it is |
| `set_floating` does nothing in mango's overview | mango ignores it while the focused output's overview is open. Close it first with `mantle.workspaces:set_overview(false)` |
| `output` is `nil` for a window on a monitor plugged in after startup | wlr binds outputs once, at connect. Restart the Supervisor after a hotplug if a dock sorts by `output` |

See also: [workspaces](workspaces.md) for the focused window and per-output workspaces.
