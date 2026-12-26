```lua
rect {
    on_click = function()
        local notifications = mantle.notifications:get()
        if notifications then
            mantle.notifications:set_dnd(not notifications.dnd)
        end
    end,
    children = {
        text {
            content = mantle.notifications:map(function(notifications)
                return notifications.dnd and "DND on" or "DND off"
            end, "DND off"),
        },
    },
}
```

<!-- reference -->

## Backend

Mantle is the `org.freedesktop.Notifications` server on the session bus.

| Contract | Behavior |
| :--- | :--- |
| Name | If `mako`, `dunst` or another daemon owns it, `feed` stays empty until that daemon exits; Mantle then takes the name and keeps it while the shell runs |
| Retention | 1000-entry FIFO; `feed` shows the newest 200 |
| Expiry | A negative `expire_timeout` means 5 s. Critical and `0` never expire. An expired entry stays open for its sender, so its actions, reply and updates still work; a `transient` one closes |
| Raising the app | `invoke_action` from a click or key press sends `ActivationToken` first, so the app may raise its window. The compositor decides: niri and mango focus it by default, Sway focuses it on a visible workspace, and Hyprland only marks it urgent unless `misc:focus_on_activate` is on. An app that ignores the token stays where it is |
| Sender quits | Its notifications stay, without actions or reply. A program that sends one and exits cannot offer actions, even if another program listens for them |
| Close reasons | `NotificationClosed` sends 1 a `transient` entry expired, 2 `dismiss` or `reply`, 3 `CloseNotification` or `invoke_action`, 4 evicted from the FIFO or the shell stopped. `reply` also emits `NotificationReplied(id, text)` |
| Body markup | Keeps `<b>`, `<i>`, `<u>`, `<a href>`, `<img src>`. Other tags lose their markup and keep their text; `script` and `style` lose both. The raw body keeps 4096 bytes, and its parsed spans 32 KiB as JSON |
| Images | A path or `file://` URI in `image-path` or `<img>` must be a regular file with a path of at most 1024 bytes under `/usr/share/icons`, `/usr/share/pixmaps`, `$XDG_DATA_HOME/icons` or `~/.icons`; an `image-path` without `/` and every action icon are theme names. Raw `image-data` (8-bit RGB or RGBA, at most 128 px a side) is spooled as `notifications/notif-<id>.png` |
| Sound | Nothing plays for a tier until `set_sound` registers a file for it, except a client's own `sound-file`. Order: `suppress-sound` or `set_app_muted` silences, critical included; else the client's `sound-file`; else `sound-name` from the freedesktop theme, only for a registered tier; else the tier's file. Every file sits under `/usr/share`, `/usr/local/share`, `/opt` or `$XDG_DATA_HOME`, has a path of at most 1024 bytes and is Ogg Vorbis or 16-bit WAV, at most 4 MiB and 30 s |

## How do I…

### List notifications and dismiss one on click

```lua
list {
    spacing = 6,
    items = mantle.notifications:map(function(notifications)
        return notifications.feed
    end),
    key = function(item) return tostring(item.id) end,
    each = function(item)
        return column {
            width = 320,
            padding = 8,
            radius = 8,
            background = "#1E1E2E",
            on_click = function() mantle.notifications:dismiss(item.id) end,
            children = {
                text { content = item.summary, font_size = 13, elide = "end", width = "fill" },
                text { content = item.app_name, font_size = 11, foreground = "#A6ADC8" },
            },
        }
    end,
}
```

See also: [Notification popups](../cookbook/notifications.md) recipe.
