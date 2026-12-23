The password never reaches Lua: a [secure field](../guide/input.md#secure-fields) with
`secure_submit = { capability = "polkit", action = "authenticate" }` sends it straight to the
Supervisor. The first submit starts polkit's helper; after that `prompt` and `messages` relay its
PAM conversation as on [`lock`](lock.md), and the same field answers each prompt.

```lua
column {
    visible = mantle.polkit:map(function(polkit)
        return polkit.active
    end, false),
    spacing = 8,
    children = {
        text {
            content = mantle.polkit:map(function(polkit)
                return polkit.message or ""
            end, ""),
        },
        text {
            content = mantle.polkit:map(function(polkit)
                return polkit.prompt and polkit.prompt.text or "Password"
            end, ""),
        },
        textfield {
            width = 280,
            height = 24,
            masked = mantle.polkit:map(function(polkit)
                return not (polkit.prompt and polkit.prompt.echo)
            end, true),
            secure_submit = { capability = "polkit", action = "authenticate" },
        },
        text {
            foreground = "#F38BA8",
            content = mantle.polkit:map(function(polkit)
                local last = polkit.messages[#polkit.messages]
                return last and last.text or polkit.error or ""
            end, ""),
        },
        list {
            direction = "horizontal",
            spacing = 8,
            items = mantle.polkit:map(function(polkit) return polkit.identities end, {}),
            key = function(identity) return tostring(identity.uid) end,
            each = function(identity)
                return rect {
                    on_click = function() mantle.polkit:select_identity(identity.uid) end,
                    children = { text { content = identity.name } },
                }
            end,
        },
        rect {
            on_click = function() mantle.polkit:cancel() end,
            children = { text { content = "Cancel" } },
        },
    },
}
```

<!-- reference -->

## Backend

On first read, registers as the authentication agent for `$XDG_SESSION_ID`'s session (or logind's
`auto` session when `$XDG_SESSION_ID` is unset or empty), at
`/org/mantle/PolicyKit1/AuthenticationAgent` with locale `en_US.UTF-8`. It registers again each
time polkitd restarts, cancelling the challenge the old polkitd held. If another agent already answers, it stays
off until polkitd restarts. polkitd accepts an answer only from uid 0, so the
[PAM code](../../supervisor/src/pam/polkit_helper.rs) hands the password to polkit's root helper at
`/run/polkit/agent-helper.socket`. The agent is [`polkit/agent.rs`](../../supervisor/src/capabilities/polkit/agent.rs).

## Gotchas

| Trap | Fix |
| :--- | :--- |
| A second program's prompt never shows | One request at a time: a request arriving while another is on screen is cancelled, and its program sees the cancel. Finish or `cancel` the first |
| Prompts go to another agent | polkit-gnome, hyprpolkitagent or similar registered first. Stop it and restart Mantle |
| The prompt stays open after a wrong password | By design: `error` says why, and the next submit starts a new helper |
| Another admin should authenticate | List `identities` and call `select_identity(uid)` from a click. The default is your own account when polkit offers it. Switching after a submit ends that attempt, which PAM may count |
| `prompt` is `nil` before anything is typed | polkit's helper starts on the first submit, because closing a helper that waits on a prompt counts as a failed attempt |

See also: [secure fields](../guide/input.md#secure-fields); [FAQ](../guide/faq.md#capabilities) for prompts that never appear.
