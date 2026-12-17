# Deepening

How to merge a cluster of shallow modules into one deep module. The kind of dependency decides the seam and the tests. Terms: [GLOSSARY.md](GLOSSARY.md).

## Dependency kinds

| Kind | Examples | Action | Tests |
| :--- | :--- | :--- | :--- |
| In-process | Pure computation, in-memory state | Merge the modules. | Through the new interface; no adapters. |
| Local substitute | Filesystem (tempdir), sysfs (`sys_root`), D-Bus (`p2p_pair()`) | Merge; the seam stays internal. | Against the local substitute. No port at the module's external interface. |
| Remote, owned | Supervisor and Renderer over the socket | Define a port at the seam; the deep module owns the logic. | Real socket in production, in-memory channel in tests. |
| External | Compositor, BlueZ, NetworkManager, PipeWire | The deep module takes the dependency as an injected port. | A mock adapter. |

## Seams

- Add a port only when it has two concrete adapters, usually production and test. One adapter is a hypothetical seam.
- A deep module can keep internal seams private. Do not expose them because a test wants them.

## Tests: replace, don't layer

- Delete the old unit tests on the shallow modules.
- Write new tests against the deepened module's interface only.
- Assert on observable results: returned values, sent frames, emitted commands. Never on internal state.
- If an internal refactor breaks a test, the test reached past the interface. Fix the test.
