# Live desktop

Ask the user before forcing anything on the live session: a swap, a restart, input, a recording, test windows.

## Swap

`just swap [args]` builds the `swap` profile, replaces the installed pair in `$CARGO_HOME/bin`
(default `~/.cargo/bin`) and restarts detached. `target/swap` is disposable. After a
Rust or dependency update, run `just sweep`: it deletes compiled files no current build uses.

## Restart

Only when asked, and never straight from an agent shell. That shell sits in the agent app's cgroup
scope, so what it starts dies with the app, and it carries the agent's environment. `just swap`
ends by starting the shell that way: follow it with `just stop`, then start the installed binary by
full path under `systemd-run --user --collect -p KillMode=process --unit=mantle-shell`, in the
foreground (no `-d`: a daemonized child dies with the unit). `KillMode=process` lets a running update
record its result after the shell stops. A transient service runs outside the agent scope with the
session's environment: `WAYLAND_DISPLAY`, `NIRI_SOCKET` or `HYPRLAND_INSTANCE_SIGNATURE`, the login
`SHELL`. Check `/proc/PID/cgroup` and `/proc/PID/environ` afterwards. Restarting the agent app takes
its own unit too, and interrupts running delegates.

## Test windows

Open them floating, unfocused and off to the side, through a temporary compositor rule removed when
the run ends. Never take focus.

## Recordings and live tests

Show a 3 to 0 countdown on the user's workspace that never takes keyboard focus. Afterwards close
the test windows, stop the test shell and refocus the workspace they were on, on every exit path.

## Away tests

`grim` hangs while the display is off: wake it first (Hyprland:
`hyprctl dispatch 'hl.dsp.dpms({ action = "on" })'`). Confirm the lock state with a screenshot, not
`LockedHint`. Take the unlock password through the host's secret prompt, never chat, and type
harmless text first to confirm focus. Relock and turn the display off when done. Never test suspend
remotely.
