# Power menu

A full-screen overlay with lock, suspend, log out, restart and power off. The last three ask for a
second click before they run, and a click outside the buttons closes the menu. A bar button opens
it, and so does `mantle toggle power_menu_open` from a keybind.

<!-- shot-alt: Five power choices in a centered row, with Power off selected. -->
```lua,shot
local open = state("power_menu_open", false)
local pending = state("power_menu_pending", "") -- the action waiting for its second click
local workspaces = mantle.workspaces -- read here: the first read starts it, and its first push comes later

local function close()
    open:set(false)
end

local function log_out()
    local current = workspaces:get()
    local compositor = current and current.compositor
    if compositor == "niri" then
        process.detach("niri", { "msg", "action", "quit", "--skip-confirmation" })
    elseif compositor == "hyprland" then
        process.detach("hyprctl", { "dispatch", "hl.dsp.exit()" })
    elseif compositor == "sway" then
        process.detach("swaymsg", { "exit" })
    elseif compositor == "mango" then
        process.detach("mmsg", { "dispatch", "quit" })
    else
        log.warn("power menu: no log out command for this compositor")
    end
end

local ACTIONS = {
    { key = "lock", label = "Lock", glyph = "system-lock-screen-symbolic",
      run = function() mantle.lock:lock() end },
    { key = "suspend", label = "Suspend", glyph = "weather-clear-night-symbolic",
      run = function() process.detach("systemctl", { "suspend" }) end },
    { key = "logout", label = "Log out", glyph = "system-log-out-symbolic", confirm = true, run = log_out },
    { key = "reboot", label = "Restart", glyph = "system-reboot-symbolic", confirm = true,
      run = function() process.detach("systemctl", { "reboot" }) end },
    { key = "poweroff", label = "Power off", glyph = "system-shutdown-symbolic", confirm = true,
      run = function() process.detach("systemctl", { "poweroff" }) end },
}

local function action_button(action)
    local over = hover("power_" .. action.key)
    local armed = pending:map(function(key) return key == action.key end)
    return rect {
        width = 120,
        height = 120,
        radius = 20,
        hover = over,
        background = computed({ over, armed }, function(hovered, is_armed)
            if is_armed then return "#f38ba8" end
            return hovered and "#45475a" or "#313244"
        end),
        animate = { background = 120, scale = { duration = 120, easing = "out_cubic" } },
        scale = over:map(function(hovered) return hovered and 1.05 or 1 end),
        on_click = function()
            if action.confirm and pending:get() ~= action.key then
                pending:set(action.key)
                return
            end
            close()
            action.run()
        end,
        children = {
            column {
                align_h = "center",
                align_v = "center",
                spacing = 10,
                children = {
                    icon {
                        name = action.glyph,
                        size = 36,
                        align_h = "center",
                        foreground = armed:map(function(is_armed) return is_armed and "#1e1e2e" or "#cdd6f4" end),
                    },
                    text {
                        content = armed:map(function(is_armed) return is_armed and "Click again" or action.label end),
                        align_h = "center",
                        foreground = armed:map(function(is_armed) return is_armed and "#1e1e2e" or "#cdd6f4" end),
                    },
                },
            },
        },
    }
end

local buttons = {}
for index, action in ipairs(ACTIONS) do
    buttons[index] = action_button(action)
end

return {
    panel {
        id = "bar",
        layer = "top",
        anchor = { top = true, left = true, right = true },
        width = "fill",
        height = 32,
        exclusive_zone = true,
        child = row {
            width = "fill",
            height = "fill",
            padding = { left = 8, right = 8 },
            background = "#1e1e2e",
            children = {
                rect { width = "fill" },
                rect {
                    align_v = "center",
                    padding = 6,
                    radius = 6,
                    on_click = function() open:set(true) end,
                    children = { icon { name = "system-shutdown-symbolic", size = 16, foreground = "#f38ba8" } },
                },
            },
        },
    },
    panel {
        id = "power_menu",
        layer = "overlay",
        output = "active",
        anchor = { top = true, bottom = true, left = true, right = true },
        width = "fill",
        height = "fill",
        exclusive_zone = "ignore",
        visible = open,
        reset_on_close = { pending }, -- a reopened menu never starts armed
        child = rect {
            width = "fill",
            height = "fill",
            background = "#11111bcc",
            opacity = 1, -- `from` needs the property set
            animate = { opacity = { duration = 150, from = 0 } },
            children = {
                rect { width = "fill", height = "fill", on_click = close }, -- outside click
                row { align_h = "center", align_v = "center", spacing = 16, children = buttons },
            },
        },
    },
}
```

## How it works

- `process.detach` runs `systemctl` and the compositor's quit command as programs that outlive the shell, so a shutdown is never cut short by the shell exiting ([process.detach](../guide/processes.md#processdetach)).
- Log out branches on `mantle.workspaces`' `compositor` field ([workspaces](../capabilities/workspaces.md)).
- Lock goes through the lock capability, which needs a declared lock screen ([lock screen](lock-screen.md), [lock](../capabilities/lock.md)).
- `reset_on_close = { pending }` disarms the menu whenever it closes, whether a click, a run action or `mantle toggle` closed it ([reset on close](../surfaces/index.md#reset-on-close)).
- One named state, `pending`, holds the armed action; a second click on the same button runs it ([named state](../guide/signals.md#named-state)).
- A full-size `rect` under the row closes the menu; the row is declared after it, so it is on top ([close an overlay](../surfaces/panel.md#close-an-overlay-on-an-outside-click)).
- `hover` drives the tint and a `scale` tween, which does not re-lay out the row ([hover](../guide/input.md#hover), [animation](../guide/animation.md)).

## Variations

| Change | Edit |
| :--- | :--- |
| No confirmation | Remove `confirm = true` from the entries |
| Hibernate | Add `{ key = "hibernate", label = "Hibernate", glyph = "drive-harddisk-symbolic", confirm = true, run = function() process.detach("systemctl", { "hibernate" }) end }` |
| Hyprland 0.56 or older with `hyprland.conf` | `process.detach("hyprctl", { "dispatch", "exit" })` |
| Vertical list | `column` instead of `row`, and `width = 240, height = 56` on each button with a `row` inside |
| Open from a keybind | Bind `mantle toggle power_menu_open` |
