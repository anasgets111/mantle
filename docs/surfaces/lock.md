# lock

The session lock screen: one `ext_session_lock_surface_v1` per connected output, covering it for as
long as the compositor holds the session locked. Declaring a `lock` does not lock;
`mantle.lock:lock()` does, and only a correct password typed into its secure field unlocks.
The lock's state (`active`, `prompt`, `messages`, `authenticating`, `attempts`, `error`, `unlocking`) and actions are on
the [lock capability](../capabilities/lock.md). Rules every role shares are in [surfaces](index.md).

<!-- shot-alt: A lock screen: a large 12:45 clock and the date, the output name, a rounded password field, and a pink hint reading Wrong password (2). -->
```lua,shot
mantle.lock:set_unlock_animation(250)

local up = mantle.lock:map(function(lock) return lock.active and not lock.unlocking end, false)

local function now(format)
    return mantle.clock:map(function(clock) return os.date(format, clock.time) end, "")
end

local hint = mantle.lock:map(function(lock)
    if lock.error ~= "" then return string.format("%s (%d)", lock.error, lock.attempts) end
    if lock.authenticating then return "Checking…" end
    if lock.prompt then return lock.prompt.text end
    return lock.active and "Enter your password" or "Locking…"
end, "")

local lock_screen = lock {
    id = "lock",
    background = "#11111b",
    child = function(output)
        return column {
            width = "fill", height = "fill", align_v = "center", spacing = 12,
            opacity = up:map(function(on) return on and 1 or 0 end),
            animate = { opacity = { duration = 200, from = 0 } },
            children = {
                text { content = now("%H:%M"), font_size = 72, font_weight = 700, foreground = "#cdd6f4", align_h = "center" },
                text { content = now("%A, %d %B"), font_size = 16, foreground = "#a6adc8", align_h = "center" },
                text { content = output, font_size = 12, foreground = "#6c7086", align_h = "center", margin = { top = 24 } },
                rect {
                    width = 300, align_h = "center", padding = { left = 16, right = 16, top = 10, bottom = 10 },
                    radius = 999, background = "#1e1e2e", border_width = 1, border_color = "#45475a",
                    children = {
                        textfield {
                            width = "fill",
                            height = 20,
                            placeholder = "Password",
                            mask_character = "•",
                            masked = mantle.lock:map(function(lock) return not (lock.prompt and lock.prompt.echo) end, true),
                            secure_submit = { capability = "lock", action = "authenticate" },
                        },
                    },
                },
                text {
                    content = hint,
                    foreground = mantle.lock:map(function(lock) return lock.error ~= "" and "#f38ba8" or "#a6adc8" end, "#a6adc8"),
                    align_h = "center",
                },
            },
        }
    end,
}

action("lock", function() mantle.lock:lock() end)

return { lock_screen }
```

`mantle call lock` from a keybind ([action](../guide/scripting.md#action)) locks the session. Each
output gets its own card; the field is typable as soon as the compositor gives the lock the
keyboard, with no click. After a correct password the lock stays up 250 ms while the card fades
out, then the session unlocks.

## Properties

A `lock` takes `id`, `child` and the [common and box node properties](../nodes/index.md), minus
the ones the protocol owns.

<!-- Generated from renderer/src/layout/node/properties.rs by `just stubs`: edit the table there. -->
| Property | Type | Default | Behaviour |
| :--- | :--- | :--- | :--- |
| `id` | `string` | Required | The surface's identity across reloads, unique among surfaces. A `panel`'s or `lock`'s per-output instances are `"{id}@{output}"`; `output = "active"` keeps the bare `id` |
| `child` | `Node\|fun(output: string): Node?\|Bound` | None | The root's content. A function runs per output instance with its connector name; `nil` leaves that instance empty ([per-output child](index.md#per-output-child)) |
| `width` | `nil` | None | Refused: the lock covers each output |
| `height` | `nil` | None | Refused, as `width` |
| `visible` | `nil` | None | Refused: the session lock decides when it shows |
<!-- End of the generated table. -->

`output` and `anchor` are refused too: the protocol owns coverage and lifetime. The root is the
output's size; give children `"fill"` to cover it. A reload that renames `id` while the session is
locked is refused with a warning in `mantle log`. A config declares at most one `lock`; a second
is refused at evaluation.

## When a lock is refused

The compositor keeps the session locked if the shell dies, so a lock screen with no way to type a
password leaves only a VT switch. `mantle.lock:lock()` checks the lock screen before it
asks the compositor. A refusal leaves the session unlocked and puts the reason in `mantle.lock`'s
`error` and in [`mantle.rescue`](../capabilities/index.md#renderer-members).

| Condition | Result |
| :--- | :--- |
| The config declares no `lock` | Refused |
| No lock instance holds exactly one shown [secure field](../guide/input.md#secure-fields), with `secure_submit = { capability = "lock", action = "authenticate" }` | Refused. A hidden field does not count; a second shown secure field of any target refuses too |
| Another client already holds the session lock | The compositor denies it; reported in `error` and `mantle.rescue` |
| While locked, a reload leaves no lock instance with that single field | The reload is refused and the lock screen on screen stays |
| The compositor ends a held lock by its own mechanism | The session is unlocked; the reason goes to `mantle.rescue` only |

The field's keystrokes go to PAM and never reach Lua. Window previews have
[a rule of their own](../nodes/capture.md#while-the-session-is-locked).

## While a password is checked

Dim the field or change a text from `authenticating`. Never bind `disabled` on the lock's field: a
disabled field cannot take a password, so the shell refuses every update that leaves the lock
without one, and the lock screen stops updating until the check ends. A second submit is already
refused while `authenticating` is `true`.

```lua
local checking = mantle.lock:map(function(lock) return lock.authenticating end, false)

return lock {
    id = "lock",
    child = column {
        width = "fill", height = "fill", align_v = "center", spacing = 8,
        children = {
            textfield {
                width = 300, height = 20, align_h = "center",
                opacity = checking:map(function(on) return on and 0.5 or 1 end),
                secure_submit = { capability = "lock", action = "authenticate" },
            },
            text { align_h = "center", content = checking:map(function(on) return on and "Checking…" or "" end) },
        },
    },
}
```

## How do I…

| Task | Answer |
| :--- | :--- |
| Lock from a keybind | `action("lock", ...)` as in the example, then `mantle call lock` |
| Show "wrong password" | Read `error` and `attempts` from `mantle.lock`, as the example's `hint` does |
| Show that PAM is checking | Read `authenticating`, and [leave the field enabled](#while-a-password-is-checked) |
| Animate the lock screen out | `set_unlock_animation` with the animation's length, and drive `opacity` or `scale` from `unlocking` ([lock capability](../capabilities/lock.md)) |
| Animate it in | Drive the same property from `active`; `animate.from` covers the first frame |
| Show the desktop wallpaper behind it | An `image` in the per-output `child`, keyed by `output` ([per-output content](panel.md#per-output-content)) |
| Put a clock on it | `mantle.clock:map(function(clock) return os.date("%H:%M", clock.time) end, "")` |
| Add an unlock button beside the field | A clickable node with `submits_secure = true` sends the field like Enter ([pointer](../guide/input.md#pointer)). Give it and the field an `accessible_name` so Tab and screen readers reach both ([keyboard controls](../guide/input.md#keyboard-controls-and-accessibility)) |
| Lock before suspend | Nothing to add. The shell holds a logind `sleep` delay inhibitor from start until it exits, so any suspend (lid, `systemctl suspend`, a power menu) with a `lock` and its password field in the config locks first and waits up to 3 s for the lock screen to show, then goes ahead. Already locked or refused, it does not wait; a lock animating out after a correct password stays up. Without a `lock`, or after a reload that removes it, a suspend goes ahead at once without locking. logind's `InhibitDelayMaxSec` (default 5 s) caps the wait; a lock that misses it logs a warning. If logind refuses the inhibitor, a suspend still asks for the lock but does not wait for it, and a warning says so |

## Gotchas

| Trap | Fix |
| :--- | :--- |
| The lock screen freezes while a password is checked | Its field is `disabled` meanwhile. Never disable it; show `authenticating` by text or opacity ([example](#while-a-password-is-checked)) |
| `mantle call lock` does nothing | Read `mantle.lock`'s `error`: the config declares no `lock`, or its tree lacks exactly one shown secure field |
| Two secure fields in one lock tree make the lock refuse | One shown secure field per lock tree; hide the others |
| A reload while locked is ignored | It removed the lock's password field; the running lock screen stays. Fix the file |
| Renaming the lock's `id` while locked is refused | Save the rename again after unlocking |
| `visible`, `width`, `height`, `output` or `anchor` on a `lock` is refused | Remove them; the lock always covers every output |
| The card's exit animation is cut off | The session unlocks when the `set_unlock_animation` time ends; make it at least the animation's length |

See also: [lock capability](../capabilities/lock.md), [secure fields](../guide/input.md#secure-fields),
[surfaces](index.md), [animation](../guide/animation.md).

Source: [lock spec](../../renderer/src/layout/node/spec.rs),
[at most one lock](../../renderer/src/lua/surfaces.rs),
[session lock](../../renderer/src/wayland/lock.rs),
[authenticate check](../../renderer/src/layout/secure_submit.rs),
[rename while locked](../../renderer/src/wayland/output.rs),
[lock before sleep](../../supervisor/src/capabilities/lock/sleep.rs).
