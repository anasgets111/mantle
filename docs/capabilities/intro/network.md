```lua
text {
    content = mantle.network:map(function(network)
        if not network.connected then
            return "offline"
        elseif network.ssid == "Ethernet" then
            return "wired"
        elseif not network.ssid then
            return "connected" -- mobile broadband, a bridge or a VPN
        end
        local wifi = network.wifi_devices[1] -- the primary interface
        return string.format("%s %d%%", network.ssid, wifi and wifi.strength or 0)
    end, ""),
}
```

<!-- reference -->

## Backend

| Contract | Behavior |
| :--- | :--- |
| Updates | Every manager, device-list, device-state, access-point, association and saved-profile change re-reads the whole state from NetworkManager. A hotplugged adapter rescans the device set |
| Devices | `wifi_devices` lists each Wi-Fi interface by name, primary first, with its association, scan, address and access points; `{}` without Wi-Fi hardware. Flat join fields describe the one join on any device. Actions without `_device` use the primary. Wired fields describe the first activated wired device |
| Connectivity | `connected` only means a default route. `connectivity` is NetworkManager's `Connectivity`: it checks when a connection comes up, periodically, and on `check_connectivity()`, which needs polkit's `org.freedesktop.NetworkManager.network-control`. `connectivity_check = false` means NetworkManager has no check configured or it is turned off: `"full"` then only means a default route, and no portal is found |
| Toggles | Networking through `Enable`, Wi-Fi through `WirelessEnabled` |
| Scan | `RequestScan`. The device's `scanning` turns `true` on the call and `false` when `LastScan` moves or NetworkManager refuses |
| Access points | The associated one's strength is live. The others' are read when they appear and after each scan, when NetworkManager updates them |
| Connect | A saved profile or an open network in range joins at once. Anything else sets `password_ssid` and waits for the key from a `secure_submit = { capability = "network", action = "connect" }` field ([secure fields](../guide/input.md#secure-fields)); the key never reaches Lua |
| New networks | A new profile asks for the security of the access points in range: WPA and WPA2 (also beside WPA3), WPA3-only, WEP or Enhanced Open. With none in range it asks for WPA with a key, or none without. An enterprise network needs more than a password: `connect` fails at once with "this network needs more than a password, which is not supported", without a prompt. One saved by another tool joins as usual |
| Impossible key | Refused before NetworkManager starts the join, so the current connection stays up; `connect_error` says why and `password_ssid` is set again. A WPA or WPA2 key is 8 to 63 bytes, or 64 hex digits; a WEP key is at most 64 bytes; WPA3-only has no length rule. An empty key is refused for a new network in range that needs one, and a key for one that takes none |
| Wrong WEP key | WEP usually cannot tell a wrong key: the join gets no address and fails with "connection failed", and the profile stays. `forget` it to type another key |
| Join verdict | Watched for up to 90 s, then the join is stopped. A rejected key sets `password_ssid` again. A new network's profile, key included, is saved when the join starts and deleted if the key is rejected; NetworkManager also reports a rejected key when a secured network stops answering, so a right one may have to be typed again. The profile stays after any other failure; a key retyped for a saved profile reaches disk only once NetworkManager accepts it |
| Abort | `abort_connect` deletes a profile the join created, else deactivates the join |
| VPN profiles | `vpns` lists saved profiles of type `vpn` (plugin VPNs) and `wireguard`, by name. `active` and `activating` follow NetworkManager's active connections, so a VPN started elsewhere shows too. An edited profile is re-read |
| VPN activation | `connect_vpn(uuid)` calls `ActivateConnection` and watches the verdict for 90 s, not counting time on that profile's secret prompt; at 90 s it deactivates the attempt. A failure lands in `vpn_error`; `disconnect_vpn` or `cancel_vpn_secret` during the attempt sets none. A second `connect_vpn` for a profile already waiting does nothing. Only profiles NetworkManager manages: no VPN client the shell runs itself |
| VPN secrets | The engine registers a NetworkManager secret agent, answering only NetworkManager itself. When an activation needs secrets, `vpn_secret` lists the `fields` to enter and waits for `secure_submit` fields named `request.id .. "/" .. field`; the last one answers NetworkManager. One request at a time: a second is refused. `cancel_vpn_secret` or a 120 s wait fails the activation; a NetworkManager restart clears the request. Nothing is stored; NetworkManager asks again when a secret is agent-owned |
| VPN secret scope | Only `vpn` and `wireguard` requests are answered; other connection types get "no secrets", as with no agent. Fields come from NetworkManager's hints, else from the profile's `<key>-flags` entries marked agent-owned or not saved. WireGuard asks for `private-key` only; a peer's preshared key and a plugin's `x-vpn-message` text are not handled. Registering needs polkit's `org.freedesktop.NetworkManager.network-control`; without it a warning is logged and VPN activation still works for secrets NetworkManager already stores. NetworkManager takes one agent per identifier per user, so only the first running shell gets prompts; a second logs the same warning |
| Missing | Stays `nil`. The next generation's first read retries |

Use `scan_device(id)`, `connect_device(ssid, hidden, id)` and `disconnect_wifi_device(id)` to target an entry in `wifi_devices`. An unknown or removed ID is never switched to another device: all three log a warning and return. Without Wi-Fi hardware, `scan` and `disconnect_wifi` do nothing; `connect` reports an error in the flat `connect_error` field. A password prompt keeps its selected device through submission and activation. Only one password prompt or join attempt is tracked across all devices. Starting another settles the previous join first.

## How do I…

### Ask for a Wi-Fi password

A click on an `available_networks` entry of a `wifi_devices` interface calls `mantle.network:connect(entry.ssid, false)`;
a secured one without a saved profile then sets `password_ssid`. Show the field while it is set. Escape clears a secure
field and keeps it armed, then calls its `on_cancel`, the place to call `cancel_connect`:

```lua
local asking = mantle.network:map(function(network)
    return network.password_ssid ~= nil
end, false)

return column {
    visible = asking,
    spacing = 6,
    children = {
        text {
            content = mantle.network:map(function(network)
                return network.password_ssid and ("Password for " .. network.password_ssid) or ""
            end, ""),
        },
        textfield {
            width = 240,
            height = 24,
            placeholder = "Password",
            secure_submit = { capability = "network", action = "connect" },
            on_cancel = function() mantle.network:cancel_connect() end,
        },
    },
}
```

### Send the user to a captive portal

Open a plain `http` address, which the portal can redirect to its login page; it cannot redirect `https` without a
certificate error. `check_connectivity` clears the row at once after the login:

```lua
return row {
    visible = mantle.network:map(function(network) return network.connectivity == "portal" end, false),
    spacing = 12,
    children = {
        text {
            content = "Log in to this network",
            on_click = function() mantle.applications:open_url("http://neverssl.com") end,
        },
        text {
            content = "Check again",
            on_click = function() mantle.network:check_connectivity() end,
        },
    },
}
```

### List and toggle a VPN

Which profile counts as the preferred one is the shell's call; `vpns` carries what it needs:

```lua
return column {
    spacing = 4,
    children = mantle.network:map(function(network)
        local rows = {}
        for _, vpn in ipairs(network.vpns) do
            rows[#rows + 1] = row {
                on_click = function()
                    if vpn.active or vpn.activating then
                        mantle.network:disconnect_vpn(vpn.uuid)
                    else
                        mantle.network:connect_vpn(vpn.uuid)
                    end
                end,
                children = { text { content = vpn.id .. (vpn.active and " (on)" or "") } },
            }
        end
        return rows
    end, {}),
}
```

### Ask for a VPN secret

NetworkManager's request sets `vpn_secret`; show one secure field per entry of `fields`. `cancel_vpn_secret`
drops the whole request, not one field, and fails the activation. Here a first Escape clears the field and
a second cancels. `retry` is `true` after rejected secrets:

```lua
local request = mantle.network:map(function(network) return network.vpn_secret end)

return column {
    visible = request:map(function(secret) return secret ~= nil end),
    spacing = 6,
    children = request:map(function(secret)
        local rows = {}
        for _, field in ipairs(secret and secret.fields or {}) do
            rows[#rows + 1] = textfield {
                width = 240,
                height = 24,
                placeholder = field,
                secure_submit = { capability = "network", action = "vpn_secret", name = secret.id .. "/" .. field },
                on_cancel = function(cleared)
                    if not cleared then mantle.network:cancel_vpn_secret() end
                end,
            }
        end
        return rows
    end),
}
```

### Know whether a join worked

A failed `connect` lands in `connect_error`:

```lua
text {
    foreground = "#F38BA8",
    content = mantle.network:map(function(network)
        local failure = network.connect_error
        return failure and (failure.ssid .. ": " .. failure.message) or ""
    end, ""),
}
```

## Gotchas

| Trap | Fix |
| :--- | :--- |
| A `wifi_devices` entry's `available_networks` has a row with `ssid == ""` | Hidden networks broadcast no name; they merge into one nameless row. Skip it and join hidden networks with `connect(ssid, true)` |
| A network name shows `�` | Its name is not UTF-8, and `�` stands for the bytes Lua cannot show. `connect` and `forget` act on the network in range under that name. When two networks in range read the same, `connect` sets `connect_error` to "several networks share this name" and `forget` deletes nothing; out of range, `connect` with such a name fails with "network not found" |
| A hidden network asks for a password even when open | Its security is unknown until it answers. Enter on the empty field joins it as open |
