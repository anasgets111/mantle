# icon

A square icon from an icon theme, or from a file path. Use it for app icons, status
glyphs and tray items. Symbolic (SVG) icons take a tint. For photos and artwork at their own aspect
ratio, use an [`image`](image.md).

The focused window's icon and title. [`mantle.applications`](../capabilities/applications.md) maps a
window's `app_id` to its desktop entry, whose `icon` is a theme name:

<!-- shot-alt: A small status icon beside a truncated file path. -->
```lua,shot
local focused_icon = computed({ mantle.applications, mantle.workspaces }, function(apps, workspaces)
    local client = workspaces.active_client
    if client == nil then return "" end
    local index = apps.by_app_id[client.app_id] or apps.by_app_id[string.lower(client.app_id)]
    return index and apps.entries[index].icon or ""
end, "")

local app_badge = row {
    spacing = 8, padding = { left = 8, right = 12, top = 6, bottom = 6 }, radius = 8, background = "#313244",
    children = {
        icon { name = focused_icon, size = 20, align_v = "center" },
        text { content = mantle.workspaces:map(function(w)
            return w.active_client and w.active_client.title or ""
        end, ""), max_width = 200, elide = "end", align_v = "center", foreground = "#CDD6F4" },
    },
}

return app_badge
```

## Properties

`icon` takes the [common properties](index.md#common-properties), plus:

<!-- Generated from renderer/src/layout/node/properties.rs by `just stubs`: edit the table there. -->
| Property | Type | Default | Behaviour |
| :--- | :--- | :--- | :--- |
| `name` | `string\|(string\|Bound)[]\|Bound` | `""` | An icon theme name (`"firefox"`, `"audio-volume-high-symbolic"`), looked up at the drawn size, or an image path (absolute, or `~/` under `$HOME`), used as is. `""` or a name the theme lacks draws nothing. A list draws the first entry that resolves: see [fallback names](#fallback-names) |
| `size` | `number\|Bound` | `12` | The box is `size` × `size` px, not range-checked; the picture inside is rasterized at most 8192 px a side and scaled up past that |
| `foreground` | `Color\|Bound` | The file's own colours | Colour for the SVG's `currentColor` (CSS `color`), which tints symbolic icons; a `-symbolic` icon with no `currentColor` is recoloured whole, hard-coded fills included. Full-colour icons ignore it |
<!-- End of the generated table. -->

### Fallback names

A list in `name` draws the first entry that resolves, so an app's own icon falls back to a generic
one:

```lua
return icon { name = { "org.example.App-symbolic", "org.example.App", "application-x-executable" }, size = 24 }
```

| Entry | In a list |
| :--- | :--- |
| Theme name | Skipped without a warning when the theme and its fallbacks lack it. With an [`icon_theme`](../guide/scripting.md#icon_theme) set, each name goes through both themes before the next name. A theme switch tries the whole list again, so an earlier name can win |
| Path, absolute or `~/` | Skipped while no regular file is there. Deleting the file redraws the icon with the next entry. Under `/usr`, `/opt`, `/nix` and `/var/lib/flatpak`, which are not watched, it changes at the icon's next repaint, as it does when a missing file appears. A file that exists but does not decode draws nothing |
| `""` | Skipped |
| Signal | Read like any other. One that reads `nil` is an error, since it would leave a hole; map it to `""` |
| Anything else | An invalid value for `name`, like a number on its own |

When every entry fails, the icon draws nothing and `mantle log` warns once per theme with the whole
list. An empty list draws nothing and logs nothing.

The shell remembers what each name resolved to, misses included. A config reload or a theme switch
looks every name up again, so reload after installing an icon that should replace its fallback.

An explicit `width` or `height` overrides that axis of the square; the icon draws at the shorter
side, centred.

[`icon_theme`](../guide/scripting.md#icon_theme) sets a theme for the shell alone, tried first. The
desktop's theme is the portal's `org.gnome.desktop.interface` `icon-theme` (what
`gsettings set org.gnome.desktop.interface icon-theme` writes), else `gtk-icon-theme-name` from
`$XDG_CONFIG_HOME/gtk-4.0/settings.ini`, else `gtk-3.0/settings.ini`, else `hicolor`. A
change through the portal redraws every icon at once; a `settings.ini` edit shows after a shell
restart. Files load as PNG, JPEG, WebP, GIF, ICO, BMP, SVG or SVGZ; an SVG has the limits an
[`image`](image.md) has.

## How do I…

| Task | Answer |
| :--- | :--- |
| Show an app's icon | The example above |
| Tint a symbolic icon | `foreground = "#CDD6F4"` on a `-symbolic` name |
| Show a tray item's icon | `name = item.icon_name or item.icon_path`: both spellings work ([tray](../capabilities/tray.md)) |
| Show a notification's app icon | `name = notification.app_icon` ([notifications](../capabilities/notifications.md)) |
| Make an icon button | Give the `icon` an `on_click`, or put it in a `rect` with padding and `on_click` for a bigger target |
| Put a badge on an icon | Layer them in a [`rect`](rect.md) |

## Gotchas

| Trap | Fix |
| :--- | :--- |
| An icon draws nothing | The theme and its fallbacks lack the name; `mantle log` warns once per theme. Check `/usr/share/icons/<theme>`, or pass an absolute path or `~/` under `$HOME` |
| An icon file added to a theme draws nothing | A theme with an `icon-theme.cache` is looked up through it, as GTK apps do, and a file dropped into an existing subdirectory leaves the cache current. Run `gtk-update-icon-cache -f <theme dir>`, then reload the config, since the shell remembers a missing name. An `.svgz`, `.ico` or `.bmp` icon is found in such a theme only in a scalable directory, since the cache never lists those formats |
| `foreground` does not change a colour icon | Only SVGs that use `currentColor` (symbolic icons) take it |
| The wrong theme's icons appear | Set the theme with `gsettings set org.gnome.desktop.interface icon-theme <theme>` (needs `xdg-desktop-portal` with a GTK or GNOME backend). Without the portal, set `gtk-icon-theme-name` in `settings.ini` and restart the shell |
| Only the shell should use another theme | [`icon_theme("Papirus")`](../guide/scripting.md#icon_theme) in `shell.lua` |
| An icon is smaller than its box | It draws at the shorter side of `width`/`height`. Keep them equal, or use `size` alone |
| An icon given as a relative path draws nothing | A relative `name` is a theme name, and one with a slash matches none. Use `mantle.config_dir .. "/icons/x.svg"` |

See also: [image](image.md), [capabilities](../capabilities/index.md).

Source: [vocabulary](../../renderer/src/layout/node/properties.rs), [content parsers](../../renderer/src/layout/node/content.rs),
[theme lookup](../../renderer/src/image/icons.rs), [decode](../../renderer/src/image/decode.rs),
[icon draw](../../renderer/src/layout/paint/build.rs).
