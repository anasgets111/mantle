//! Memory measurement harness (ADR-0043 decision 1): `/proc/[pid]/smaps_rollup` supplies PSS/USS;
//! `/proc/[pid]/fdinfo/*` supplies DRM residency. It reports, never evicts shell state: total PSS
//! for supervisor plus the live renderer (item 1, against the 50 MiB-per-monitor budget), both
//! processes' USS, since PSS shifts when the other process maps or unmaps a shared page and
//! only USS is that process alone (item 2), and GPU residency, never folded into PSS because
//! real drivers omit it from `smaps`. A renderer with no DRM client falls back to [`nvml`].

pub(crate) mod nvml;

use std::collections::HashMap;
use std::io;

use shared::{Malloc, debug, info};
use std::path::Path;
use std::time::Duration;

/// Passed in at the one production call site, [`log_sample`], instead of being reached for inside
/// the readers, so a test can point them at a tempdir of fake files. Every sysfs and procfs reader
/// in `capabilities` takes its root the same way.
const PROC_ROOT: &str = "/proc";

/// One process's `smaps_rollup`, in KiB, `/proc`'s native unit. [`report_line`] converts to MiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rollup {
    pub(crate) pss: u64,
    pub(crate) uss: u64,
}

/// One DRM client's memory from `/proc/[pid]/fdinfo/[fd]`. `pdev`+`client_id` dedupes fds sharing a
/// `drm-client-id` in [`fold_drm_clients`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DrmClient {
    pub(crate) pdev: String,
    pub(crate) client_id: u64,
    pub(crate) resident: u64,
    pub(crate) shared: u64,
}

/// A process's deduped GPU footprint; `clients` counts clients, not fds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Gpu {
    pub(crate) resident: u64,
    pub(crate) shared: u64,
    pub(crate) clients: usize,
}

/// One process's PSS/USS from `smaps_rollup` and GPU residency from `fdinfo`.
#[derive(Debug)]
pub(crate) struct ProcessMemory {
    pub(crate) rollup: Rollup,
    pub(crate) gpu: Gpu,
}

/// A capability's last payload in serialized bytes, pushes sent, and pushes deduped as equal.
pub(crate) type SnapshotStat = (&'static str, usize, u32, u32);

/// Supervisor plus the renderer, keyed by generation. A renderer already exited at read time is
/// absent, not an error (see [`sample`]).
#[derive(Debug)]
pub(crate) struct Sample {
    pub(crate) supervisor: ProcessMemory,
    pub(crate) malloc: Malloc,
    /// Every `last_snapshots` entry, largest first. The map is keyed by the closed
    /// [`Capability`](shared::Capability) roster, so only the values can grow, and this is the
    /// only place that growth is visible.
    pub(crate) snapshots: Vec<SnapshotStat>,
    pub(crate) renderer: Option<(u32, ProcessMemory)>,
    /// The renderer's VRAM in KiB from [`nvml`], read only when its `fdinfo` showed no DRM client.
    pub(crate) renderer_nvml: Option<u64>,
}

/// Parses `smaps_rollup` into PSS and USS. Missing `Pss:` yields `None`: a truncated rollup is not
/// a zero-byte process. Match the key before the first `:` exactly; `Pss_Dirty`, `Pss_Anon`,
/// `Pss_File`, `Pss_Shmem`, and `SwapPss` would fool a prefix match (ADR-0043 decision 1 item 1).
/// USS is `Private_Clean + Private_Dirty` (decision 1 item 2), pages nothing else maps.
pub(crate) fn parse_rollup(text: &str) -> Option<Rollup> {
    let mut pss = None;
    let mut private_clean = 0u64;
    let mut private_dirty = 0u64;
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else { continue };
        let Some(kib) = parse_rollup_kib(value) else { continue };
        match key.trim() {
            "Pss" => pss = Some(kib),
            "Private_Clean" => private_clean = kib,
            "Private_Dirty" => private_dirty = kib,
            _ => {}
        }
    }
    Some(Rollup { pss: pss?, uss: private_clean + private_dirty })
}

/// `smaps_rollup` values are `<number> kB`, the kernel's long-standing name for KiB. Unlike DRM
/// fdinfo, no competing unit exists here.
fn parse_rollup_kib(value: &str) -> Option<u64> {
    value.split_whitespace().next()?.parse().ok()
}

/// Parses `/proc/[pid]/fdinfo/[fd]` into [`DrmClient`], or `None` without `drm-driver:`. Fields
/// are `key:` TAB `value`; strip `:` after splitting because `drm-pdev` values such as
/// `0000:00:02.0` contain colons. Sum `drm-resident-<region>:` fields, falling back to
/// `drm-memory-<region>:` only when none exist. Never add both, or new-field drivers double count.
/// Sum `drm-shared-<region>:` likewise; ignore `drm-total-*`, `drm-active-*`, `drm-purgeable-*`,
/// and `drm-engine-*` nanoseconds.
pub(crate) fn parse_drm_client(text: &str) -> Option<DrmClient> {
    let mut has_driver = false;
    let mut pdev = None;
    let mut client_id = None;
    // Track modern naming separately from its value: an unparseable value must not look absent and
    // fall back to a legacy number; a genuine zero must not fall back either.
    let mut saw_resident_key = false;
    let mut resident: u64 = 0;
    let mut shared: u64 = 0;
    let mut legacy_memory: u64 = 0;

    for line in text.lines() {
        let Some((key, value)) = line.split_once('\t') else { continue };
        let key = key.trim_end_matches(':');
        let value = value.trim();
        if key == "drm-driver" {
            has_driver = true;
        } else if key == "drm-pdev" {
            pdev = Some(value.to_string());
        } else if key == "drm-client-id" {
            client_id = value.parse().ok();
        } else if key.starts_with("drm-resident-") {
            saw_resident_key = true;
            resident += parse_drm_kib(value).unwrap_or(0);
        } else if key.starts_with("drm-shared-") {
            shared += parse_drm_kib(value).unwrap_or(0);
        } else if key.starts_with("drm-memory-") {
            legacy_memory += parse_drm_kib(value).unwrap_or(0);
        }
    }

    if !has_driver {
        return None;
    }
    let resident = if saw_resident_key { resident } else { legacy_memory };
    Some(DrmClient { pdev: pdev?, client_id: client_id?, resident, shared })
}

/// A `drm-resident-<region>`, `drm-shared-<region>`, or `drm-memory-<region>` value: `279968 KiB`,
/// `40 MiB`, or a unitless byte count. DRM core's `print_size` divides by 1K while the value stays
/// 1K-aligned, so one field prints in all three forms as it grows; accepting only `KiB` read a
/// MiB-aligned total as zero. An unknown unit is still refused rather than guessed at.
fn parse_drm_kib(value: &str) -> Option<u64> {
    let mut parts = value.split_whitespace();
    let number: u64 = parts.next()?.parse().ok()?;
    let kib = match parts.next() {
        None => number / 1024,
        Some("KiB") => number,
        Some("MiB") => number * 1024,
        Some(_) => return None,
    };
    parts.next().is_none().then_some(kib)
}

/// Dedupes by `(pdev, client_id)` before summing. One client can hold many fds with the same id
/// (live: three fds reported `drm-client-id: 4` with identical bytes), so summing triples counts.
/// Keeps the first fd seen.
pub(crate) fn fold_drm_clients(clients: impl IntoIterator<Item = DrmClient>) -> Gpu {
    let mut kept: HashMap<(String, u64), DrmClient> = HashMap::new();
    for client in clients {
        kept.entry((client.pdev.clone(), client.client_id)).or_insert(client);
    }
    let resident = kept.values().map(|client| client.resident).sum();
    let shared = kept.values().map(|client| client.shared).sum();
    Gpu { resident, shared, clients: kept.len() }
}

/// One log line per sample. `total pss` sums supervisor and renderer PSS (ADR-0043 decision 1
/// item 1, against 50 MiB per monitor); GPU stays on the renderer clause because `smaps` omits it.
/// DRM client count shows [`fold_drm_clients`]
/// deduped rather than summed: `1` beside a plausible number is measured, not luck.
pub(crate) fn report_line(label: &str, sample: &Sample) -> String {
    let total_pss: u64 =
        sample.supervisor.rollup.pss + sample.renderer.iter().map(|(_, memory)| memory.rollup.pss).sum::<u64>();
    let mut line = format!(
        "{label}: total pss {:.1} MiB; supervisor pss {:.1} MiB uss {:.1} MiB \
         (malloc in_use {:.1} free {:.1} arena {:.1} mmap {:.1} MiB)",
        mib(total_pss),
        mib(sample.supervisor.rollup.pss),
        mib(sample.supervisor.rollup.uss),
        mib_from_bytes(sample.malloc.in_use),
        mib_from_bytes(sample.malloc.free),
        mib_from_bytes(sample.malloc.arena),
        mib_from_bytes(sample.malloc.mmapped),
    );
    if !sample.snapshots.is_empty() {
        let sizes: Vec<String> = sample
            .snapshots
            .iter()
            .map(|(capability, bytes, sent, deduped)| format!("{capability}={bytes}B/{sent}/{deduped}"))
            .collect();
        line.push_str(&format!("; snapshots bytes/sent/deduped {}", sizes.join(" ")));
    }
    if let Some((generation_id, memory)) = &sample.renderer {
        line.push_str(&format!(
            "; generation {generation_id} pss {:.1} MiB uss {:.1} MiB ",
            mib(memory.rollup.pss),
            mib(memory.rollup.uss)
        ));
        line.push_str(&match sample.renderer_nvml {
            Some(kib) => format!("gpu {:.1} MiB (nvml)", mib(kib)),
            None => format!(
                "gpu {:.1} MiB ({:.1} MiB shared, {} drm client(s))",
                mib(memory.gpu.resident),
                mib(memory.gpu.shared),
                memory.gpu.clients
            ),
        });
    }
    line
}

fn mib(kib: u64) -> f64 {
    kib as f64 / 1024.0
}

/// `mallinfo2` counts bytes where `smaps` counts KiB.
fn mib_from_bytes(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

/// Reads `smaps_rollup` and readable `fdinfo` under `<proc_root>/<who>` (`who` is a pid or
/// `"self"`). A missing/malformed rollup errors; no DRM fds is a zeroed [`Gpu`].
fn read_process_memory(proc_root: &Path, who: &str) -> io::Result<ProcessMemory> {
    let process_dir = proc_root.join(who);
    let rollup_path = process_dir.join("smaps_rollup");
    let rollup = parse_rollup(&std::fs::read_to_string(&rollup_path)?).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, format!("{} has no Pss: line", rollup_path.display()))
    })?;
    Ok(ProcessMemory { rollup, gpu: read_gpu(&process_dir) })
}

/// Sums DRM residency across `<process_dir>/fdinfo`. A missing directory or fd vanishing between
/// `read_dir` and `read` (normal, as fds close constantly) means no DRM memory, not an error.
fn read_gpu(process_dir: &Path) -> Gpu {
    let Ok(entries) = std::fs::read_dir(process_dir.join("fdinfo")) else {
        return fold_drm_clients(std::iter::empty());
    };
    let clients = entries
        .flatten()
        .filter_map(|entry| std::fs::read_to_string(entry.path()).ok().and_then(|text| parse_drm_client(&text)));
    fold_drm_clients(clients)
}

/// Reads `<proc_root>/self`, then the renderer's `(generation_id, pid)`. A pid that already exited
/// is logged and skipped; only the supervisor read is fatal.
pub(crate) fn sample(
    proc_root: &Path,
    renderer: Option<(u32, u32)>,
    snapshots: Vec<SnapshotStat>,
) -> io::Result<Sample> {
    let supervisor = read_process_memory(proc_root, "self")?;
    debug!(2; "supervisor memory sampled: pss={} uss={} gpu_resident={}", supervisor.rollup.pss, supervisor.rollup.uss, supervisor.gpu.resident);
    let renderer = renderer.and_then(|(generation_id, pid)| match read_process_memory(proc_root, &pid.to_string()) {
        Ok(memory) => Some((generation_id, memory)),
        Err(err) => {
            debug!("generation {generation_id} (pid {pid}) could not be sampled, skipping: {err}");
            None
        }
    });
    Ok(Sample { supervisor, malloc: Malloc::now(), snapshots, renderer, renderer_nvml: None })
}

/// Builds the `--profile` steady-state sampler (ADR-0043 amendment), or `None`. `smaps_rollup` is
/// always externally readable, so an always-on timer adds only a log line. First tick is one
/// period out because a new Renderer is not steady; `Skip` keeps a late sampler current.
pub(crate) fn sampler(period: Option<Duration>) -> Option<tokio::time::Interval> {
    let period = period?;
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    Some(interval)
}

/// Reads and logs one sample across the Supervisor and the authoritative Renderer (ADR-0043
/// decision 1), from `main.rs`'s steady-state timer. A reaped `Child` with `id() == None` is left
/// out, not reported as zero.
pub(crate) fn log_sample(label: &str, generation_id: u32, child: &tokio::process::Child, snapshots: Vec<SnapshotStat>) {
    match sample(Path::new(PROC_ROOT), child.id().map(|pid| (generation_id, pid)), snapshots) {
        // A count that climbs between samples is a task leak.
        Ok(mut sample) => {
            if let Some((_, memory)) = &sample.renderer
                // Not `clients == 0`: a client with no memory keys leaves resident at 0 too.
                && memory.gpu.resident == 0
            {
                sample.renderer_nvml = child.id().and_then(nvml::resident_kib);
            }
            info!(
                "{}; tasks {}",
                report_line(label, &sample),
                tokio::runtime::Handle::current().metrics().num_alive_tasks()
            )
        }
        Err(err) => debug!("{label} sample failed: {err}"),
    }
}

/// `select!` arm for the steady-state sampler. Off means never resolve: `Option<Interval>` cannot
/// be ticked directly, and resolving would spin the loop. `Interval::tick` and `pending` are both
/// cancel-safe as `select!` requires.
pub(crate) async fn tick_sampler(interval: &mut Option<tokio::time::Interval>) -> Option<tokio::time::Instant> {
    match interval {
        Some(interval) => Some(interval.tick().await),
        None => std::future::pending().await,
    }
}
