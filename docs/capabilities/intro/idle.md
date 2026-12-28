`mantle.idle` reads like the others (`:get`, `:map`, `:on_change`) but has no actions. Its
thresholds take Lua callbacks, which cannot cross to the Supervisor, so it has [methods](#methods)
instead. Any method, `:get` included, starts it.

```lua
local dimmed = state("dimmed", false)

mantle.idle:register_threshold(300, function()
    dimmed:set(true)
end, function()
    dimmed:set(false)
end)
```

<!-- reference -->

## Methods

| Method | Contract |
| :--- | :--- |
| `:register_threshold(seconds, on_idle, on_resume)` | Runs `on_idle` after `seconds` (1 to 4294967, whole) without input and `on_resume(cause)` when that idle ends or input follows a non-input resume. Returns an integer handle. If this idle period already passed `seconds` for another registration, `on_idle` runs at once |
| `:cancel_threshold(handle)` | Drops one registration. An unknown or cancelled handle is a no-op |
| `:inhibit(reason)` | Takes one hold on a logind `idle` block inhibitor. Counted: two calls need two releases |
| `:release_inhibit()` | Releases one hold; with none held, a no-op |

`on_resume` receives `"input"` for user input, `"activity"` when the compositor's regular idle
notification resumes before input is confirmed, or `"inhibitor"` when logind blocks idle. An
`"activity"` or `"inhibitor"` callback can be followed by `"input"` for the same idle period. On a
protocol v1 compositor there is no input-only listener; its regular resume is reported as
`"input"` and may also represent compositor-specific activity such as a presence sensor.

| Event | Thresholds | Inhibit holds |
| :--- | :--- | :--- |
| In-place reload | Dropped before the config evaluates again; top-level `register_threshold` calls re-register. The same `seconds` keeps its timer and does not re-run `on_idle` this idle period. A save that fails to evaluate keeps the previous ones | Kept |
| Renderer replacement | Dropped | Dropped |

## Backend

| Part | Behaviour |
| :--- | :--- |
| Thresholds | `ext_idle_notifier_v1` on the Supervisor's own Wayland connection. Missing protocol: thresholds never fire, logged once. A compositor slow to answer at startup is waited for, logged after 5 s |
| Inhibit | Every hold, from any generation, shares one logind `Inhibit("idle", "block")` fd, closed when the last hold goes |
| ScreenSaver | Hosts `org.freedesktop.ScreenSaver` when the name is free. A browser's video hold arrives here, directly or through xdg-desktop-portal, and takes the same fd. A client that leaves the bus loses its holds |
| PowerManagement | Hosts `org.freedesktop.PowerManagement` (`org.freedesktop.PowerManagement.Inhibit` at `/org/freedesktop/PowerManagement/Inhibit`) when the name is free. Takes a shared logind `Inhibit("sleep", "block")` fd, publishes clients in `sleep_inhibitors` and `sleep_inhibited`, and never stops idle thresholds. A client that leaves the bus loses its holds |
| Gate | Mantle, not logind, acts on idle, so it honours inhibitors itself. While logind's `BlockInhibited` names `idle`, idled thresholds get `on_resume("inhibitor")` and none fire; input during the hold sends `on_resume("input")`. On release, ones still idle get `on_idle` again |
| Sleep | Logind `sleep` block inhibitors (such as `systemd-inhibit --what=sleep`) are published as `sleep_inhibited` and `sleep_inhibitors` on the same `BlockInhibited` watch, excluding `delay` inhibitors. They do not stop idle thresholds |
| Compositor holds | A Wayland idle inhibitor shows when the shortest threshold's input-only twin fires and the normal notification does not, or when the normal one resumes alone because a hold began on an idle seat, so it needs a registered threshold and an idle seat. It sets `inhibited` and adds one holder with an empty `who`. After a detected hold, input resuming sets `compositor_hold_stale`, removes the unconfirmed holder from `inhibitors`, and keeps `inhibited` at its last value until the next idle threshold |

## How do I…

### Keep the screen awake (caffeine)

The hold survives reloads, so [named state](../guide/signals.md#named-state) records it:

```lua
local caffeine = state("caffeine", false)

return rect {
    on_click = function()
        if caffeine:get() then
            mantle.idle:release_inhibit()
        else
            mantle.idle:inhibit("caffeine")
        end
        caffeine:set(not caffeine:get())
    end,
    children = {
        text {
            content = computed({ caffeine, mantle.idle }, function(held, idle)
                if held then
                    return "awake (held)"
                elseif idle.inhibited then
                    return "awake (another app)"
                end
                return "idle allowed"
            end, "idle allowed"),
        },
    },
}
```

## Gotchas

| Trap | Fix |
| :--- | :--- |
| `register_threshold` inside `on_change`, a timer or a click handler | Each call adds a registration that lives until the next reload. Register once at top level, or keep the handle and `cancel_threshold` it |
| An `inhibit` hold that never ends | Holds survive reloads and are counted. Record the hold in a `state` and release once per `inhibit` |
| A threshold never fires while a video plays | Something holds idle off and `inhibited` is `true`. Draw `inhibitors` to show who |

See also: [Lock screen](../cookbook/lock-screen.md) recipe, which locks after an idle threshold.
