# Performance work

- A performance change needs an A/B against `main` on real hardware, not only headless. Headless timing can invert.
- Judge memory by the settled figure (PSS about 30 s after load) against `main`: it must not grow,
  and a peak that is freed is fine.
- `just heaptrack [renderer|supervisor] [secs]` runs a dev build under heaptrack for `secs`
  (default 900), then restores the installed shell. It replaces the running shell, so ask first
  ([Live desktop](live.md)).
