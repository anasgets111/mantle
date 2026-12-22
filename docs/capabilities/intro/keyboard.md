```lua
rect {
    on_click = function()
        local keyboard = mantle.keyboard:get()
        if keyboard and keyboard.layout_count > 1 then
            mantle.keyboard:switch_layout((keyboard.active_layout_index + 1) % keyboard.layout_count)
        end
    end,
    children = {
        text {
            content = mantle.keyboard:map(function(keyboard)
                return (keyboard.active_layout_short or keyboard.active_layout) .. (keyboard.caps_lock and " ⇪" or "")
            end, ""),
        },
    },
}
```

<!-- reference -->

## Backend

| Part | Source | Without it |
| :--- | :--- | :--- |
| Lock keys | `EV_LED` events from the first `/dev/input` device with a Caps Lock LED; a replugged keyboard is reopened | sysfs `*::capslock`, `*::numlock`, `*::scrolllock` polled every 250 ms; with none of those, `false` |
| Backlight | Reads sysfs `*::kbd_backlight`, writes through logind's `SetBrightness` | `backlight_percent = nil`; `set_backlight` is logged and ignored |
| Layout | The event stream [`workspaces`](workspaces.md) reads: niri's layout events, Hyprland's `devices` for the keyboard marked `main` (the one typed on last), sway's `GET_INPUTS` for the first keyboard that lists layouts, or mango's `keyboardlayout` name | `active_layout = ""`, `layout_count = 0`; `switch_layout` is logged and ignored. mango reports only the active layout, so `layouts` is `nil`, `layout_count` stays `0` and `switch_layout` is ignored |
| Codes and short names | xkeyboard-config's `/usr/share/X11/xkb/rules/evdev.xml`, looked up by display name. Hyprland reports the codes itself | `code` (except on Hyprland) and `short` are `nil` |

A code is `layout` or `layout(variant)`, the way xkb's own `xkb_symbols` files write it.
`string.match(code, "^[^(]+")` is the layout alone.

The first push comes when `keyboard` starts, with whatever layout the compositor has reported.

## Gotchas

| Trap | Fix |
| :--- | :--- |
| `caps_lock` changes up to 250 ms after the key | The Supervisor cannot read `/dev/input`, so it polls sysfs. Add the user to the `input` group |
| `backlight_percent` misses a change another program made | It refreshes only on hardware hotkeys and `set_backlight`. Change it through `set_backlight` |
| `active_layout_code` is `nil` for a layout that has a name | Its name is not in `evdev.xml` (a custom layout, or one from `evdev.extras.xml`), or two layouts share it (`"Mara"`). Fall back to `active_layout` |
| `switch_layout` on niri with an index above 255 does nothing | niri takes a `u8`; the call is logged and dropped |

See also: [brightness](brightness.md) for the screen backlight.
