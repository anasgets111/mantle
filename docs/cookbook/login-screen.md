# Login screen

A greetd login screen: type a user name, answer PAM's prompts, and click the session name to pick
another. It remembers the last user and session.

<!-- shot-alt: A login card for alice with a password field, an authentication error and the Niri session. -->
```lua,shot
local greeter = mantle.greeter
local saved = persistent_table { path = "~/state/login-screen.json", defaults = { user = "", session = "" } }

-- The remembered session while it is still installed, else the first.
local function chosen(sessions)
    for index, session in ipairs(sessions) do
        if session.id == saved.session:get() then return session, index end
    end
    return sessions[1], 1
end

greeter:on_change(function(login)
    local session = chosen(login.sessions)
    if login.authenticated and not login.starting and session then
        saved:set("user", login.user)
        greeter:start_session(session.id)
    end
end)

local function lines(login)
    local said = {}
    for _, message in ipairs(login.messages) do
        said[#said + 1] = message.text
    end
    if login.error ~= "" then said[#said + 1] = login.error end
    return table.concat(said, "\n")
end

-- What PAM said while it waits for a finger. greetd finishes that scan even after a switch of user.
local scan = state("scan", "")
local FINISHING = "Finishing the last fingerprint scan…"
greeter:on_change(function(login, was)
    if login.prompt or login.error ~= "" or login.authenticated then
        scan:set("")
    elseif #login.messages > 0 then
        scan:set(lines(login))
    elseif scan:get() ~= "" and was and was.user ~= login.user then
        scan:set(FINISHING)
        timer(10000, function() if scan:get() == FINISHING then scan:set("") end end)
    end
end)

local hint = computed({ greeter, scan }, function(login, scanning)
    if login.starting then return "Starting…" end
    if scanning ~= "" then return scanning end
    if login.authenticating then return "Checking…" end
    return lines(login)
end, "")

local session_name = computed({ greeter, saved.session }, function(login)
    local session = login and chosen(login.sessions)
    return session and session.name or "No sessions installed"
end)

local function field(props)
    props.width, props.height, props.font_size, props.foreground = "fill", 40, 16, "#cdd6f4"
    return rect {
        width = 320,
        align_h = "center",
        padding = { left = 16, right = 16 },
        radius = 20,
        background = "#1e1e2e",
        children = { textfield(props) },
    }
end

-- The name just submitted, so the password field takes over before `greeter` answers.
local named = state("named", "")
local user_focus = focus_target("user")
local user_field = field {
    autofocus = true,
    focus_target = user_focus,
    placeholder = saved.user:map(function(user) return user ~= "" and user .. " (Enter)" or "User" end, "User"),
    on_submit = function(user)
        named:set(user ~= "" and user or saved.user:get())
        greeter:login(named:get())
    end,
}

local answer_field = field {
    placeholder = greeter:map(function(login) return login.prompt and login.prompt.text or "Password" end, ""),
    masked = greeter:map(function(login) return not (login.prompt and login.prompt.echo) end, true),
    secure_submit = { capability = "greeter", action = "authenticate" },
    on_cancel = function(cleared)
        if cleared then return end
        named:set("")
        greeter:cancel()
    end,
}

return {
    panel {
        id = "login",
        layer = "top",
        anchor = { top = true, bottom = true, left = true, right = true },
        output = "active",
        keyboard_interactivity = "exclusive",
        background = "#11111b",
        child = column {
            width = "fill",
            height = "fill",
            align_h = "center",
            align_v = "center",
            spacing = 16,
            children = computed({ greeter, named }, function(login, name)
                local user = login.user ~= "" and login.user or name
                return {
                    text { content = user == "" and "Welcome" or user, font_size = 28, foreground = "#cdd6f4", align_h = "center" },
                    user == "" and user_field or answer_field,
                    text { content = hint, foreground = "#f38ba8", align_h = "center", text_align = "center" },
                    rect {
                        align_h = "center",
                        on_click = function()
                            local _, index = chosen(login.sessions)
                            local following = login.sessions[index + 1] or login.sessions[1]
                            if following then saved:set("session", following.id) end
                            user_focus:request()
                        end,
                        children = {
                            text {
                                foreground = "#a6adc8",
                                content = session_name,
                            },
                        },
                    },
                }
            end, {}),
        },
    },
}
```

## Set it up

You need greetd and a compositor for the login screen to run in, and xorg-xinit to offer X11 sessions.
Run the steps as root.

1. Save the recipe as `/etc/greetd/mantle/shell.lua`. Only root may be able to edit it or anything
   above it, or Mantle refuses to start as a greeter ([what is checked](../capabilities/greeter.md#backend)).
2. Give the greeter's account a home it cannot write to, with one directory that it can:

   ```sh
   install -d /var/lib/greeter && install -d -o greeter -g greeter /var/lib/greeter/state
   usermod -d /var/lib/greeter greeter
   ```

   greetd runs `~/.profile` before the login screen, so an account that can write one there controls
   the screen. Turning that off with `source_profile = false` would also skip `/etc/profile` and
   `~/.profile` in every user's session.
3. Write the compositor's config from [the table below](#compositor).
4. Point greetd at it in `/etc/greetd/config.toml`:

   ```toml
   [terminal]
   vt = 1

   [default_session]
   command = "systemd-cat -t greeter sway --config /etc/greetd/sway-config"
   user = "greeter"
   ```

5. Try the config as the greeter before relying on it:
   `runuser -u greeter -- env GREETD_SOCK=none mantle check -c /etc/greetd/mantle`.
6. Log in through it once while your current login still works. Set `vt` to a console nothing else uses,
   such as `8`, log out of your desktop, and on a text console (Ctrl+Alt+F3) run `systemctl start greetd`.
   The screen switches to it; Ctrl+Alt and that F key bring it back. Restarting greetd later closes a
   desktop started through it.
7. If you have a display manager, disable it, since only one can be `display-manager.service`:
   `systemctl disable sddm`, with yours for `sddm`.
8. Run `systemctl enable greetd` and reboot.

### If you cannot log in

1. Press Ctrl+Alt+F3 and log in on the text console.
2. `journalctl -b -t greeter` says what went wrong: `systemd-cat` sends the compositor's and Mantle's
   errors there. After a few failed starts greetd gives up and the screen stays black.
3. To go back, run `sudo systemctl disable --now greetd`, then `sudo systemctl enable --now sddm` if
   you had one.

### Compositor

greetd starts the session when the whole greeter has exited, so the compositor must end with Mantle.

| Compositor | `command`, after `systemd-cat -t greeter` | In its config |
| :--- | :--- | :--- |
| sway | `sway --config /etc/greetd/sway-config` | `exec "mantle -c /etc/greetd/mantle; swaymsg exit"` |
| niri | `niri --config /etc/greetd/niri.kdl` | `spawn-sh-at-startup "mantle -c /etc/greetd/mantle; niri msg action quit --skip-confirmation"` and `hotkey-overlay { skip-at-startup; }` |
| Hyprland | `Hyprland --config /etc/greetd/hyprland.lua` | `hl.on("hyprland.start", function() hl.exec_cmd("mantle -c /etc/greetd/mantle; hyprctl dispatch 'hl.dsp.exit()'") end)` |

## With or without a desktop shell

A login screen is an ordinary config that needs nothing from a desktop shell. People do it three ways:

| Way | What the two share |
| :--- | :--- |
| Separate project | Nothing, like the recipe above |
| Shared theme | Colours and a wallpaper, copied in as data |
| Same design | A Lua module that draws both the lock and the login screen |

Install fonts system-wide: the greeter's account cannot see `~/.local/share/fonts`.

### Shared theme

The shell saves its theme and copies it in as root. `pkexec` asks for the password through your polkit
agent ([polkit](../capabilities/polkit.md)); cancelling it changes nothing.

```lua
local theme = { background = "#2d1b3d", foreground = "#ffd1dc" }
local copy = os.getenv("HOME") .. "/.local/state/myshell/theme.json"
action("share_theme", function()
    file.write(copy, json.encode(theme), nil, function(_, err)
        if err then return log.warn(err) end
        local wallpaper = os.getenv("HOME") .. "/wallpaper.png"
        process.capture("pkexec", { "install", "-m644", copy, wallpaper, "/etc/greetd/mantle/" }, function(_, code)
            if code ~= 0 then log.warn("the login theme was not copied") end
        end)
    end)
end)
```

The login screen reads it and keeps its own value for anything missing or malformed:

```lua
local defaults = { background = "#11111b", foreground = "#cdd6f4" }
local theme = state("theme", defaults)
file.read(mantle.config_dir .. "/theme.json", function(text)
    local found, merged = text and json.decode(text), {}
    for name, default in pairs(defaults) do
        local colour = type(found) == "table" and found[name]
        merged[name] = type(colour) == "string" and colour:match("^#%x%x%x%x%x%x$") or default
    end
    theme:set(merged)
end)
```

### Same design

`mantle.lock` and `mantle.greeter` share `prompt`, `messages`, `authenticating` and `error`, so one
module can take the capability's name. The login screen adds a user name and a session picker.

```lua,fragment
-- auth.lua, called as auth.field("lock") and auth.field("greeter")
function auth.field(capability)
    return textfield {
        masked = mantle[capability]:map(function(now) return not (now.prompt and now.prompt.echo) end, true),
        secure_submit = { capability = capability, action = "authenticate" },
    }
end
```

A theme file is only data. A Lua file is code that runs before login, so copy one deliberately, never
from a script that runs by itself. To keep one copy, link the shell to the login screen's:
`ln -s /etc/greetd/mantle/auth.lua ~/.config/mantle/`. Mantle refuses the reverse.

## Variations

| Change | Edit |
| :--- | :--- |
| Fingerprint | Call `greeter:begin()` right after `greeter:login(…)`, and put `auth sufficient pam_fprintd.so max-tries=1 timeout=10` above the `auth include` line of `/etc/pam.d/greetd`. The scan then takes at most 10 s, against 90 s with the defaults, 3 tries of 30 s. greetd does nothing else until it ends: a password typed meanwhile is held, and another user's login waits. Switching user during it counts as a failed password |
| Unlock GNOME Keyring | In `/etc/pam.d/greetd`, add `-auth optional pam_gnome_keyring.so` after the `auth` lines and `-session optional pam_gnome_keyring.so auto_start` after the `session` lines. Without them apps ask for the keyring's password after login |
| Cursor theme | Set it in the login compositor's config, such as niri's `cursor { xcursor-theme "…"; }`. The theme must be installed system-wide |
| Power buttons | `process.detach("systemctl", { "poweroff" })` from an `on_click`; logind allows it while nobody else is logged in |
| Every monitor | Make `child` a function and drop `output` ([per-output child](../surfaces/index.md#per-output-child)) |

Source: [`greeter`](../../supervisor/src/capabilities/greeter/mod.rs), [`greetd.rs`](../../supervisor/src/pam/greetd.rs).
