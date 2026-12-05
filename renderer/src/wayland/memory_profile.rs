//! Reports where the Renderer's heap sits under `mantle --profile`. `smaps` already
//! says how much a generation holds (`supervisor/src/memory.rs`, ADR-0043); it cannot say which
//! subsystem holds it. A 16h session measured 120.8 MB RSS against 84.8 MB fresh, 48 MB of it in
//! glibc's `[heap]` against `image`'s 16 MB `TEXTURE_BUDGET`, with no drift while idle.
//! That shape needs per-subsystem counters read at the same instant, which is what this prints.
//!
//! `mallinfo2`'s in-use/free split is the load-bearing pair: growing `in_use` is a live leak,
//! while a growing `free` under a flat `in_use` is glibc holding freed chunks that a `malloc_trim`
//! could hand back. Nothing else here distinguishes those two, and they have opposite fixes.
//!
//! Off reads no counters, since `MemoryProfile` is an `Option` and the report interval gates the
//! collecting closure.

use std::time::{Duration, Instant};

use shared::{Malloc, debug, info};

/// One instant's per-subsystem byte and entry counts. Built by the caller, which owns every
/// source; this module only formats and diffs, so [`render`] stays pure and testable.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Census {
    /// `ImageCache::resident_bytes`: uploaded texture bytes across `Ready` slots.
    pub image_bytes: u64,
    /// Slots occupied right now, read live off the map.
    pub image_ready: u64,
    pub image_pending: u64,
    /// Failures, releases and uploads since start. Totals, not live reads: the paint drains the
    /// evicted/landed queues before a report samples them, and `CACHE_CAPACITY` eviction reclaims
    /// a `Failed` entry like any other, so a live count would drop failures already reported.
    pub image_failed: u64,
    pub image_evicted: u64,
    pub image_landed: u64,
    /// Memoized measurements, against `SHAPE_CACHE_CAPACITY`.
    pub shape_entries: u64,
    /// Bytes of the shape cache's entries, against `SHAPE_CACHE_BYTES`. Excludes `HashMap` overhead, which is
    /// why this is `approx` in the report: it is a floor, not a total.
    pub shape_bytes: u64,
    /// `mlua::Lua::used_memory`: the Lua VM's own heap, which the config's tables and closures
    /// live in. Rust allocations the VM merely points at are not counted here.
    pub lua_bytes: u64,
    /// Retained surface trees and their total node count.
    pub scene_surfaces: u64,
    pub scene_nodes: u64,
    /// Live `mlua::Value`s across every retained node's `properties` map, the one place scene
    /// growth reaches the Lua heap.
    pub scene_properties: u64,
    /// `TextPainter` offscreens: pooled scratch images and kept layers, with their bytes.
    pub pool_images: u64,
    pub pool_bytes: u64,
    pub layers: u64,
    pub layer_bytes: u64,
    pub malloc: Malloc,
}

/// The biggest retained trees by node count, largest first. Separate from [`Census`] because it
/// owns `String`s and so cannot be `Copy` alongside the counters the report diffs.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct Surfaces(pub Vec<(String, usize)>);

/// Accumulates nothing: each report is one instant's reading beside the previous one, because
/// every counter here is a level rather than a rate.
pub struct MemoryProfile {
    interval: Duration,
    started: Instant,
    window_started: Instant,
    /// The reading this one is diffed against, and the first one taken, so a report shows both
    /// the step since the last window and the drift since startup.
    previous: Option<Census>,
    first: Option<Census>,
}

impl MemoryProfile {
    /// `Some` only under `--profile`.
    pub fn from_env() -> Option<Self> {
        let interval = shared::profile_interval()?;
        debug!("memory profile on, reporting every {}s", interval.as_secs());
        let now = Instant::now();
        Some(Self { interval, started: now, window_started: now, previous: None, first: None })
    }

    /// Reports when the window is up, reading `collect` only then. The turn loop calls this every
    /// turn, so the closure keeps a whole-scene walk off the idle path.
    pub fn maybe_report(&mut self, collect: impl FnOnce() -> (Census, Surfaces)) {
        if self.window_started.elapsed() < self.interval {
            return;
        }
        let (census, surfaces) = collect();
        let malloc = Malloc::now();
        let census = Census { malloc, ..census };
        info!("{}", render(self.started.elapsed(), &census, self.previous.as_ref(), self.first.as_ref()));
        info!("{}", render_surfaces(self.started.elapsed(), &surfaces));
        self.first.get_or_insert(census);
        self.previous = Some(census);
        self.window_started = Instant::now();
    }
}

/// Pure report formatting. Prints levels, then the step since `previous`, then the drift since
/// `first`, because a leak is visible in the third column long before it is in the first.
fn render(uptime: Duration, now: &Census, previous: Option<&Census>, first: Option<&Census>) -> String {
    let mib = |bytes: u64| bytes as f64 / (1024.0 * 1024.0);
    let mut line = format!(
        "memory t={:.0}s: malloc arena={:.1} in_use={:.1} free={:.1} mmap={:.1} MiB \
         | image {:.1} MiB ready={} pending={} failed={} evicted={} landed={} \
         | shape entries={} approx={:.1} MiB | lua {:.1} MiB \
         | scene surfaces={} nodes={} props={} \
         | gl pool {:.1} MiB images={} layers {:.1} MiB kept={}",
        uptime.as_secs_f64(),
        mib(now.malloc.arena),
        mib(now.malloc.in_use),
        mib(now.malloc.free),
        mib(now.malloc.mmapped),
        mib(now.image_bytes),
        now.image_ready,
        now.image_pending,
        now.image_failed,
        now.image_evicted,
        now.image_landed,
        now.shape_entries,
        mib(now.shape_bytes),
        mib(now.lua_bytes),
        now.scene_surfaces,
        now.scene_nodes,
        now.scene_properties,
        mib(now.pool_bytes),
        now.pool_images,
        mib(now.layer_bytes),
        now.layers,
    );
    if let Some(previous) = previous {
        line.push_str(&format!(" | step {}", deltas(now, previous)));
    }
    if let Some(first) = first {
        line.push_str(&format!(" | since_start {}", deltas(now, first)));
    }
    line
}

/// The heaviest trees on their own line, so a growing total can be attributed without re-running.
/// Five, because past the heaviest few a surface is usually a handful of nodes.
fn render_surfaces(uptime: Duration, surfaces: &Surfaces) -> String {
    let listed: Vec<String> = surfaces.0.iter().take(5).map(|(name, nodes)| format!("{name}={nodes}")).collect();
    format!("memory t={:.0}s: top surfaces {}", uptime.as_secs_f64(), listed.join(" "))
}

/// The numbers worth watching over time, signed, in KiB because the interesting steps are
/// hundreds of KiB long before they are megabytes.
fn deltas(now: &Census, earlier: &Census) -> String {
    let kib = |now: u64, earlier: u64| (now as i64 - earlier as i64) as f64 / 1024.0;
    format!(
        "in_use={:+.0} free={:+.0} image={:+.0} lua={:+.0} pool={:+.0} layers={:+.0} KiB shape={:+} nodes={:+}",
        kib(now.malloc.in_use, earlier.malloc.in_use),
        kib(now.malloc.free, earlier.malloc.free),
        kib(now.image_bytes, earlier.image_bytes),
        kib(now.lua_bytes, earlier.lua_bytes),
        kib(now.pool_bytes, earlier.pool_bytes),
        kib(now.layer_bytes, earlier.layer_bytes),
        now.shape_entries as i64 - earlier.shape_entries as i64,
        now.scene_nodes as i64 - earlier.scene_nodes as i64,
    )
}
