Declare files with [`persistent_table`](../guide/scripting.md#persistent_table): it sends these
actions and exposes each key as a signal. Saving, outside edits and a broken file are covered
there.

<!-- reference -->

## Backend

Plain JSON files at absolute paths (`~/` is expanded before it reaches the Supervisor), watched with inotify. A `set` pushes at once; the save follows
1 s after the last one, at most 2 s after the first, and at shell exit. Another writer's change, another shell's included, gets missing defaults refilled and
pushes.
