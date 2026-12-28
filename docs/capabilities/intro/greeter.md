A login screen for [greetd](https://git.sr.ht/~kennylevinsen/greetd), which keeps PAM, sessions and
seats. `login(user)` names the account; the first submit starts greetd's PAM conversation, which
`prompt` and `messages` relay as on [`lock`](lock.md). One
[secure field](../guide/input.md#secure-fields) answers every prompt, and its text never reaches
Lua. Once `authenticated`, `start_session(id)` starts one of `sessions` and Mantle exits.

The [Login screen](../cookbook/login-screen.md) recipe is a whole config with the greetd setup.

<!-- reference -->

## Backend

| Contract | Behavior |
| :--- | :--- |
| Connection | `$GREETD_SOCK`, which greetd sets for its greeter alone. Without it `available` is `false` and every action is ignored |
| Config ownership | With `$GREETD_SOCK` set, `mantle` and `mantle check` refuse a config someone but root can edit, and name the path. The config directory, everything in it, every directory above, and wherever a symlink among them leads must belong to root and be writable by nobody else, through a group, mode or ACL. A directory above may let a group write if it is sticky, as `/nix/store` is. Root is refused as the greeter user |
| Conversation | Starts at the first submit or `begin`. An answer typed before its prompt goes to the next masked prompt. After a failure the next submit starts another for the same user. greetd must reply within 30 s, except to an info line, where a module may wait for a finger |
| Empty answer | Enter in an empty field before any prompt acts as `begin`, which logs in an account that has no password. It answers a visible prompt, and does nothing at a hidden one, where it would count as a failed password |
| Sessions | `wayland-sessions` and `xsessions` under `$XDG_DATA_DIRS`, else `/usr/local/share` and `/usr/share`, read when the greeter starts, not on a reload. Directories and files follow the rule for the config; one that breaks it is skipped and logged. The greeter's own `~/.local/share` is never read |
| Start | Sets `XDG_SESSION_TYPE`, `XDG_SESSION_CLASS=user`, `XDG_SESSION_DESKTOP` and, from `DesktopNames`, `XDG_CURRENT_DESKTOP`. Passing them on to systemd user services is up to the session. X11 sessions run through `startx` (xorg-xinit) and are listed only where it is installed. greetd cannot take back a start that it accepts after the 30 s error: the session still opens, up to 5 s later |
| Exit | Mantle exits with status 0 once greetd accepts. greetd starts the session when the compositor around Mantle exits too, and kills it after 5 s |

## How do I…

| Task | Answer |
| :--- | :--- |
| Run a command that has no session | As root, write a `.desktop` file for it in `/usr/local/share/wayland-sessions` |
| Log in with a fingerprint | Call `begin()` after `login`, so pam_fprintd asks before anything is typed |
| List the accounts | `process.run("getent", { "passwd" }, …)` and keep uids from 1000 to 60000 ([processes](../guide/processes.md#processrun)) |
| Remember the last user | Write `user` to a [`persistent_table`](../guide/scripting.md#persistent_table) in the greeter's [state directory](../cookbook/login-screen.md#set-it-up) when `authenticated` turns true |

## Gotchas

| Trap | Fix |
| :--- | :--- |
| Switching users locks an account | Ending a login that waits at a prompt counts as a failed password, and pam_faillock locks after three. `login` alone starts nothing, so call `begin` only for a fingerprint |
| `cancel` seems to do nothing while PAM waits for a finger | `mantle.greeter` clears at once, but greetd holds every request, a cancel or another user's login included, until the scan ends. A login kept waiting for 30 s fails; submit again |
| The screen goes black after a correct password | The compositor outlived Mantle. End it on Mantle's exit ([compositor lines](../cookbook/login-screen.md#compositor)) |
| On Hyprland, GNOME's file picker never opens or its file indexer never starts | Plain Hyprland does not pass the session type and class to user services. Install uwsm and pick "Hyprland (uwsm-managed)", which does |
| A `lock` surface in a login screen cannot be unlocked | The greeter's account has no password. Leave `lock` out of its config |

See also: [Login screen](../cookbook/login-screen.md) recipe; [secure fields](../guide/input.md#secure-fields).
