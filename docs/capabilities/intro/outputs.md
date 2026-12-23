```lua
local function text_of(state)
    local pending = state and state.pending
    return pending and ("Reverting in " .. pending.seconds_left .. " s. Click to keep") or ""
end

return column {
    children = {
        list {
            items = mantle.outputs:map(function(state) return state and state.outputs or {} end),
            key = function(output) return output.name end,
            each = function(output)
                return row {
                    children = { text { content = output.name .. " " .. (output.mode or "off") } },
                    on_click = function() mantle.outputs:set(output.name, { scale = 2 }) end,
                }
            end,
        },
        row {
            children = { text { content = mantle.outputs:map(text_of) } },
            on_click = function() mantle.outputs:keep() end,
        },
    },
}
```

A `set` shows at once and changes back after 15 s unless `keep` is called, so a mode the screen cannot
show needs no visible button to undo. The countdown survives a reload and a Renderer crash. A screen that
does not change back is asked again for a minute, and `error` says so meanwhile and when Mantle gives up.
What you or another program changed since is left alone.

When the last lit screen is unplugged, Mantle lights one that it had turned off or that `power` had blanked.
One kept off goes off again once another is lit.

<!-- reference -->

## What is kept

`keep` saves to the file [`outputs_file`](../guide/scripting.md#outputs_file) names, or its default.
Mantle applies the file at start, after the compositor reloads its own config, and when a screen is
plugged in. It never edits the compositor's config, so until Mantle starts, a login shows what that
config says.

| Part | Contract |
| :--- | :--- |
| Keys | `"make model serial"`, or the connector name for a screen with no serial or with a twin connected |
| Values | [`OutputSettings`](#outputsettings), only the ones you changed. A screen kept off keeps its saved mode and scale for when it is turned on |
| Editing by hand | Read again at the next start, compositor reload, plug-in or `keep`. To forget a screen, delete its entry |
| A broken file, or one over 1 MiB | One warning in `mantle log`, and none of it is applied. `keep` sets `error` and does not overwrite it |
| Permissions | `0600`. A symlink stays, and its target is replaced |

## Backend

Needs `zwlr_output_manager_v1`: niri, Hyprland, sway, mango and other wlroots compositors have it. niri,
Hyprland and sway leave a kept screen as another program set it; elsewhere, where no event announces a
config reload, Mantle sets it back. After three times in a minute it stops, and `error` says so.

A laptop panel with the lid shut looks turned off on niri. It gets its kept mode and scale when it lights.
Mantle cannot tell a lid that opens from a screen you turned on by hand, so opening it lights a panel kept
off, which then stays on until another screen is plugged in or lit, or the compositor reloads.

## Blanking

`power_all(on)` blanks or lights every enabled screen, `power(name, on)` one. Neither is saved or counted
down, and a blanked screen stays enabled. After `power_all(false)`, or `power` on the last lit screen, all
stay dark whatever is unplugged.

| | niri | Hyprland, sway, mango |
| :--- | :--- | :--- |
| `power(name, on)` | Does nothing | Works |
| `power` of a screen | Always `nil`: niri does not say whether it is blanked | `true` or `false` |
| Lights them again | Any input, or `power_all(true)` | `power_all(true)` or `power`; input only if the compositor is set to |
| A screen plugged in while all are blanked | Stays dark with the rest | Comes up lit |
| Kept settings after a config reload meanwhile | Applied at once, still dark | Applied when the screen lights |

## Gotchas

| Trap | Fix |
| :--- | :--- |
| `set` did nothing | Read `error`. It names a mode the screen lacks, the last lit screen, or what the compositor did instead |
| The saved scale is not the one passed | Compositors round it: `1.37` becomes `1.333` on Hyprland. `keep` saves what is on screen |
| `power` does nothing on niri | niri blanks only all screens together. Call `power_all`, which works everywhere |
| A Hyprland `desc:` or catch-all rule loses `reserved`, `vrr`, `icc`, `sdr_eotf`, `supports_*` or HDR luminance after `set`, and after `revert` too | Name the connector in the rule. Hyprland merges into a rule of the same name and replaces any other, and reports none of these. A config reload brings them back |
| A panel vanished with its screen | [`mantle.screens`](index.md#renderer-members) lists only enabled screens. Put the button that turns it back on elsewhere |

See also: [idle](idle.md) to blank after a while, [brightness](brightness.md) for the backlight.
