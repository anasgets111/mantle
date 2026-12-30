```lua
mantle.updates:configure({ interval = 3600 })

return rect {
    on_click = function() mantle.updates:check() end,
    children = {
        text {
            content = mantle.updates:map(function(updates)
                if updates.checking then
                    return "…"
                end
                if #updates.packages > 0 then
                    return #updates.packages .. " updates"
                end
                -- Neither before the first check, nor ever without a supported package manager.
                return updates.check_error and "check failed" or updates.last_successful_check and "up to date" or ""
            end, "…"),
        },
    },
}
```

<!-- reference -->

## Backend

The first manager that owns `/` wins, each on `PATH` at start: `pacman` with packages in
`/var/lib/pacman/local`, else `apt-get` with packages in `/var/lib/dpkg/status`, else `dnf`. With
none, `package_manager` is `nil` and every action is ignored. The dnf and apt backends are
verified in containers only, untested on a Fedora or Ubuntu install for now.

| Part | pacman (Arch) | dnf (Fedora) | apt (Debian, Ubuntu) |
| :--- | :--- | :--- | :--- |
| Check | `checkupdates` (pacman-contrib, which needs `fakeroot`) syncs the repo databases into `~/.cache/mantle/pacman`, signatures included | Metadata goes to your cache (`~/.cache/libdnf5`). For a repo with signed metadata, the keys its `gpgkey` names are accepted into that cache without asking | Package lists download to `~/.cache/mantle/apt` |
| AUR | With `aur = true`, `<aur_helper> -Qua` lists the AUR upgrades against the synced databases, under the helper's own config (IgnorePkg, devel packages). `aur_helper` is `paru`, else `yay` | None: `aur_helper` is `nil`, `aur` is ignored | Same as dnf |
| Install | `env LC_ALL=C pkexec pacman -Syu --noconfirm --color never`, or `<aur_helper> -Syu --noconfirm --color never` with `aur` on: as you, in a system service one `pkexec` starts, whose root steps go through `systemd-run`. Without its [polkit rule](../guide/installation.md#system-files), the helper runs directly and calls `pkexec` at every root step | `pkexec env LC_ALL=C dnf upgrade -y --refresh` | `pkexec env LC_ALL=C DEBIAN_FRONTEND=noninteractive sh -c "apt-get update && apt-get -y ... upgrade --with-new-pkgs"`; a changed config file keeps your copy |
| Progress | pacman's `(2/5) upgrading name` lines; nothing while downloading, since pacman draws no progress without a tty | `[ 4/12] Upgrading name-...` lines. The total also counts removals of the old versions and, on dnf5, two setup steps; dnf5 cuts a long name to fit its column | Each `Setting up name` line against the `4 upgraded, 1 newly installed` summary; `0` while downloading |

Every check runs as you and leaves the system's package databases untouched. `pkexec` asks the
session's polkit agent, once per install: pacman, dnf and apt each install in one `pkexec` call, and
an AUR helper's root steps are covered by its [polkit rules](../guide/installation.md#system-files)
for `wheel` users. Until the install ends, code in the AUR packages it builds can run as root without
asking, even if their build fails. An installed package could already do that, but `--noconfirm` skips
the PKGBUILD review, so turn `aur` on only for packages you trust. Setuid programs such as `sudo` do not
work inside those builds. With `Chroot` or `LocalRepo` set, paru keeps asking through `pkexec`.
`reboot_required` mirrors `/run/mantle-reboot-required` through an inotify watch on `/run`, whatever
the manager.

An install outlives the shell. `$XDG_RUNTIME_DIR/mantle/install.log` holds its output and, on the last
line, its exit code, and a shell that starts later reads its progress or result from there. A shell run as a
systemd service needs `KillMode=process`: otherwise stopping it kills what records the exit code, and the
install ends with a `nil` `install_exit_code`.

What `packages` holds differs by manager:

| Field | pacman | dnf | apt |
| :--- | :--- | :--- | :--- |
| `repository` | The repo, or `"aur"` | The repo id | The suites carrying the new version, comma-joined: `"noble-updates,noble-security"` |
| `download_size` | `0` once cached | The package size | The `.deb`'s size even when cached |
| `installed_size` | From `-Si`, rounded to ~5 KiB | Exact | Exact to the KiB |
| Left out | `IgnorePkg` entries | `excludepkgs` entries | New dependencies the upgrade pulls in; a package whose upgrade would remove another, and Ubuntu's phased updates not yet offered, are held back, listed and installed by neither. `sudo apt full-upgrade` takes those |
| Duplicates | None | One entry per architecture when two of one package upgrade | None |

## How do I…

### Remember the last check across restarts

Save each successful check in a [`persistent_table`](../guide/scripting.md#persistent_table), and
send `configure` only once the file has loaded, so its seed lands before the first scheduled check.

```lua
local file = (os.getenv("HOME") or "") .. "/.local/state/myshell/updates.json"
local cache = persistent_table { path = file }

mantle.storage:on_change(function(storage, previous)
    local saved = storage.contents[file]
    if saved and not (previous and previous.contents[file]) then
        mantle.updates:configure({
            interval = 3600,
            checked_at = saved.checked_at,
            packages = saved.packages,
        })
    end
end)

mantle.updates:on_change(function(updates, previous)
    local at = updates.last_successful_check
    if at and at ~= (previous and previous.last_successful_check) then
        cache:set("checked_at", at)
        cache:set("packages", updates.packages)
    end
end)

return text {
    content = mantle.updates:map(function(updates)
        return tostring(#updates.packages)
    end, ""),
}
```

## Gotchas

| Trap | Fix |
| :--- | :--- |
| `packages` still lists everything after a successful install | `install` does not recheck. Invoke `check` from `on_change` when `installing` falls with `install_exit_code == 0` |
| `install` ends at once with `install_exit_code` `127` | `pkexec` is not installed, or no polkit agent answered it. Read `mantle.polkit` and draw its prompt ([polkit](polkit.md)), or run another agent. `126` means the prompt was dismissed |
| `installing` never rose, yet an install ended | It ended while no shell ran. `install_finished_at` later than `last_successful_check` tells one `packages` does not know of yet |
