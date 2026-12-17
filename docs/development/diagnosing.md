# Diagnosing Mantle bugs

Mantle commands for the diagnosis loop: reproduce, minimize, hypothesize, instrument, fix with a regression test, clean up probes.

- Place the bug: framework (Rust) or config (Lua). A framework bug reproduces with an inline fixture config, never a user config.
- Read `CONTEXT.md` and the ADRs in `DECISIONS.md` for the area.

## Feedback loops, cheapest first
1. A failing `cargo test -p <crate> <filter>` at the seam.
2. `mantle check -c <dir>`: evaluates a config with no display.
3. The live session: `just swap` (or `just profile=release swap` for full LTO), then `mantle log -f`. Ask the user before any live swap.
4. Probes: `MANTLE_DUMP_LAYOUT=<surface@output>` for geometry, `WAYLAND_DEBUG=1` for protocol traffic, `busctl`/`dbus-monitor` for backends, `mantle call <action>` for Lua state.

## Probes and fixes
- Temporary probes: `eprintln!` in Rust, `print()` in Lua, tagged `[DEBUG]`.
- The regression test uses an inline fixture config.
