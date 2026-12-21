# Architecture map

**[Open the map](architecture.html)**: every module of the three crates, grouped, sized by
code lines and joined by the references between them.

- **Map.** Two-way pairs are the only arrows at rest; hover a box to light what it uses and what
  uses it, and hover an arrow for the symbols behind it. Click a box to pin it and list both
  sides in the panel, which otherwise lists the two-way pairs, thinnest first. Press `/` to find a
  box, and switch the fill to churn to see where the code changes most.
- **Layers.** Boxes ranked so references point down. The few that must point up close the cycles,
  listed thinnest first.
- **Flows.** Ordered walks through startup, one Renderer turn, a capability push, an action from
  Lua, a reload and an unlock. Each step links its function.
- **Matrix.** Box by box, with two-way pairs in red.
- **Wire.** The frames each process sends on the control socket.
- **Checks.** What fails the build.

`just book` regenerates the page with `just archmap` (`tools/archmap.py`), so it always matches the
code it was built from. Nothing on it is hand-drawn except `tools/archmap.toml`: the groups, box
names and flows. A box owns every production file under its paths. A reference is any use outside
`#[cfg(test)]` modules, method calls and field reads included, that rust-analyzer resolves to an
item another box defines; external crates and module paths are left out. Churn is the commits
that touched a box in the last 90 days.

The index comes from `rust-analyzer lsif` and takes about a minute; it is cached in
`target/archmap/` until a Rust or Cargo file changes. Install it with
`rustup component add rust-analyzer`.

The build fails when a production file belongs to no box, when a flow anchor no longer names a
function, or when the count of two-way box pairs rises above `max_mutual_pairs`. Add new modules
to a box, and lower the limit when a refactor removes a pair.
