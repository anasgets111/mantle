Follow the system's dark mode and accent colour instead of hardcoding them:

```lua
return rect {
    padding = 8,
    background = mantle.appearance:map(function(appearance)
        return appearance.color_scheme == "light" and "#EFF1F5" or "#1E1E2E"
    end, "#1E1E2E"),
    border_width = 2,
    border_color = mantle.appearance:map(function(appearance)
        return appearance.accent or "#89B4FA"
    end, "#89B4FA"),
}
```

<!-- reference -->

## Backend

| Field | Portal key (`org.freedesktop.appearance`) | Default |
| :--- | :--- | :--- |
| `color_scheme` | `color-scheme`: `1` is `"dark"`, `2` is `"light"` | `"default"` |
| `accent` | `accent-color`: an sRGB triple in `[0, 1]`, as `"#rrggbb"` | `nil`, also for a triple out of range |
| `contrast` | `contrast`: `1` is `"high"` | `"normal"` |
| `reduced_motion` | `reduced-motion`: `1` is `true` | `false` |

The source is `org.freedesktop.portal.Settings` on the session bus. Mantle reads the namespace once,
then again on each `SettingChanged` in it and when `org.freedesktop.portal.Desktop` gains or loses an
owner. Any other value of a key, or a key the portal does not provide, is the default.

On niri from 26.12 Mantle also has every window draw again when one of these settings or the GTK theme
changes, whether or not your config reads `appearance`, so a window on a hidden workspace does not show its
old colours when you go to it. It does so 0.3 s after the change and again a second later; an app that
restyles more slowly can still flash. A theme changed without the portal, such as by rewriting an app's own
theme file, is not noticed.

## Gotchas

| Trap | Fix |
| :--- | :--- |
| Every field stays at its default | No portal backend owns `org.freedesktop.portal.Desktop` on the session bus. Install xdg-desktop-portal with a backend that serves Settings (GNOME, KDE and `xdg-desktop-portal-gtk` do) |
| `reduced_motion` is always `false` | The portal predates the `reduced-motion` key |
