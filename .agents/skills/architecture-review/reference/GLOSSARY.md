# Design vocabulary

Use these terms exactly. Not component, service, unit, API, boundary or wrapper.

| Term | Meaning |
| :--- | :--- |
| Module | Anything with an interface and an implementation: function, type, module, crate. |
| Interface | Everything a caller must know: signature, invariants, ordering, errors, config. |
| Implementation | The code behind the interface. |
| Depth | Leverage at the interface. A deep module has a small interface over a large implementation. |
| Seam | Where a module's interface lives, and where behavior can be swapped. |
| Adapter | The code that satisfies an interface at a seam, such as a zbus proxy or a sysfs reader. |
| Leverage | What a caller gains per unit of interface learned. |
| Locality | Bugs, logic and tests for one concern sit in one place, so a fix lands once. |

## Rules

- Deletion test. Delete the module in your head. If complexity vanishes, it was a pass-through. If it reappears across N callers, it earns its keep.
- Depth belongs to the interface. A deep module may use small internal types; do not expose them.
- The interface is the test surface. A test that has to reach past it means the module has the wrong shape.
- One adapter is a hypothetical seam. Two adapters make a real one: the session bus in production, `p2p_pair()` in tests.

## Testable interfaces

Accept dependencies instead of creating them:

```rust
fn read_battery(sys_root: &Path) -> io::Result<Battery> // testable with a tempdir
fn read_battery() -> io::Result<Battery>                // hard-codes /sys
```

Return results instead of mutating hidden state:

```rust
fn resolve(style: &Style, parent: Rect) -> Rect // testable
fn resolve(node: &mut Node)                     // writes node.rect as a side effect
```
