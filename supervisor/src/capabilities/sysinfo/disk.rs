//! Disk and partition capacity telemetry, and per-disk I/O rates from `/proc/diskstats`.

pub use shared::state::sysinfo::{DiskDevice, DiskPartition};

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use super::gpu::parse_json_u64;
use super::run_logged;

#[derive(serde::Deserialize)]
struct LsblkResponse {
    #[serde(default)]
    blockdevices: Vec<LsblkDevice>,
}

#[derive(serde::Deserialize)]
struct LsblkDevice {
    name: Option<String>,
    #[serde(rename = "type")]
    device_type: Option<String>,
    #[serde(default)]
    mountpoints: Vec<Option<String>>,
    label: Option<String>,
    partlabel: Option<String>,
    fsused: Option<serde_json::Value>,
    fssize: Option<serde_json::Value>,
    #[serde(default)]
    children: Vec<LsblkDevice>,
}

fn collect_partitions(
    node: &LsblkDevice,
    partitions: &mut Vec<DiskPartition>,
    disk_used: &mut u64,
    disk_total: &mut u64,
) {
    let used_bytes = parse_json_u64(node.fsused.as_ref()).unwrap_or(0);
    let total_bytes = parse_json_u64(node.fssize.as_ref()).unwrap_or(0);

    let points: Vec<&str> =
        node.mountpoints.iter().filter_map(|opt| opt.as_deref()).filter(|s| !s.is_empty() && *s != "[SWAP]").collect();

    if !points.is_empty() && total_bytes > 0 {
        *disk_used = disk_used.saturating_add(used_bytes);
        *disk_total = disk_total.saturating_add(total_bytes);
        let percent = ((used_bytes as u128 * 100) / total_bytes as u128).min(100) as u8;
        let label = [&node.label, &node.partlabel].into_iter().flatten().find(|l| !l.is_empty()).cloned();
        for mp in points {
            let mount_point = mp.to_string();
            partitions.push(DiskPartition { mount_point, label: label.clone(), used_bytes, total_bytes, percent });
        }
    }

    for child in &node.children {
        collect_partitions(child, partitions, disk_used, disk_total);
    }
}

/// Parses `lsblk --json --bytes` output into physical disk records; `None` for output that is not
/// `lsblk`'s JSON, so the caller keeps the last good list.
pub fn parse_lsblk(json_text: &str) -> Option<Vec<DiskDevice>> {
    let resp = serde_json::from_str::<LsblkResponse>(json_text).ok()?;

    let mut disks = Vec::new();
    for dev in resp.blockdevices {
        let Some(name) = dev.name.as_deref() else { continue };
        let dev_type = dev.device_type.as_deref().unwrap_or("");
        if dev_type != "disk" || name.starts_with("zram") || name.starts_with("loop") {
            continue;
        }

        // ponytail: a filesystem spanning multiple block devices can repeat its capacity here.
        // Use filesystem UUIDs if multi-device pools need an exact per-disk total.
        let mut partitions = Vec::new();
        let mut disk_used: u64 = 0;
        let mut disk_total: u64 = 0;
        collect_partitions(&dev, &mut partitions, &mut disk_used, &mut disk_total);
        if partitions.is_empty() {
            continue;
        }

        let percent = if disk_total > 0 { ((disk_used as u128 * 100) / disk_total as u128).min(100) as u8 } else { 0 };

        disks.push(DiskDevice {
            name: name.to_string(),
            used_bytes: disk_used,
            total_bytes: disk_total,
            percent,
            partitions,
            read_bytes_sec: 0,
            write_bytes_sec: 0,
            busy_percent: 0,
        });
    }

    Some(disks)
}

/// Set while an `lsblk` child is alive. One stuck in D-state (hung network mount) survives
/// `kill_on_drop`, so a later tick must not pile another on top.
static LSBLK_BUSY: AtomicBool = AtomicBool::new(false);

/// Reads storage topology by invoking `lsblk`. `None` on any failure, so the caller keeps the last
/// good list instead of publishing an empty one.
pub async fn read_disks() -> Option<Vec<DiskDevice>> {
    let args = ["--json", "--bytes", "--output", "NAME,TYPE,MOUNTPOINTS,LABEL,PARTLABEL,FSUSED,FSSIZE"];
    let stdout = run_logged("lsblk", &args, Duration::from_secs(3), &LSBLK_BUSY, false).await?;
    parse_lsblk(&String::from_utf8_lossy(&stdout))
}

/// Keeps each disk's I/O rates across an `lsblk` refresh, which knows only capacity, so a
/// `disk_interval` tick does not zero them until the next `io_interval` tick.
pub fn keep_io_rates(old: &[DiskDevice], fresh: &mut [DiskDevice]) {
    for disk in fresh {
        if let Some(prev) = old.iter().find(|prev| prev.name == disk.name) {
            (disk.read_bytes_sec, disk.write_bytes_sec, disk.busy_percent) =
                (prev.read_bytes_sec, prev.write_bytes_sec, prev.busy_percent);
        }
    }
}

/// Sectors read, sectors written and `io_ticks` (ms with I/O in flight) by block device name.
pub type IoSample = HashMap<String, [u64; 3]>;

/// Parses `/proc/diskstats`; fields past `io_ticks` (discard and flush, newer kernels) are ignored.
pub fn parse_diskstats(content: &str) -> IoSample {
    content
        .lines()
        .filter_map(|line| {
            let mut cols = line.split_whitespace();
            let name = cols.nth(2)?;
            let mut next = |skip| cols.nth(skip)?.parse::<u64>().ok();
            Some((name.to_string(), [next(2)?, next(3)?, next(2)?]))
        })
        .collect()
}

/// Reads `{proc_root}/diskstats`.
pub fn read_io_sample(proc_root: &Path) -> std::io::Result<IoSample> {
    Ok(parse_diskstats(&std::fs::read_to_string(proc_root.join("diskstats"))?))
}

/// Bytes read and written per second and busy percent for `name` between two samples; zeros
/// without both samples or elapsed time, and for a counter that went backwards (device reset).
pub fn io_rates(prev: &IoSample, current: &IoSample, name: &str, elapsed_secs: f64) -> (u64, u64, u8) {
    let (Some(old), Some(new)) = (prev.get(name), current.get(name)) else { return (0, 0, 0) };
    if elapsed_secs <= 0.0 {
        return (0, 0, 0);
    }
    let [read, written, ticks] = std::array::from_fn(|i| new[i].saturating_sub(old[i]) as f64);
    let bytes_sec = |sectors: f64| (sectors * 512.0 / elapsed_secs).round() as u64;
    (bytes_sec(read), bytes_sec(written), (ticks / (elapsed_secs * 10.0)).round().min(100.0) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_LSBLK: &str = r#"{"blockdevices":[
        {"name":"zram0","type":"disk","mountpoints":["[SWAP]"]},
        {"name":"nvme0n1","type":"disk","children":[
            {"name":"nvme0n1p1","type":"part","mountpoints":["/boot"],"label":"","partlabel":"EFI","fsused":60000000,"fssize":1000000000},
            {"name":"nvme0n1p2","type":"part","mountpoints":["/home","/"],"label":"Arch","partlabel":"root","fsused":50000000000,"fssize":100000000000}
        ]}
    ]}"#;

    #[test]
    fn parse_lsblk_parses_disks_and_ignores_zram() {
        let disks = parse_lsblk(SAMPLE_LSBLK).unwrap();
        assert_eq!(disks.len(), 1);
        let nvme = &disks[0];
        assert_eq!(nvme.name, "nvme0n1");
        assert_eq!(nvme.partitions.len(), 3);
        assert_eq!(nvme.partitions[0].mount_point, "/boot");
        assert_eq!(nvme.partitions[0].percent, 6);
        assert_eq!(nvme.partitions[1].mount_point, "/home");
        assert_eq!(nvme.partitions[1].percent, 50);
        assert_eq!(nvme.partitions[2].mount_point, "/");
        assert_eq!(nvme.partitions[2].percent, 50);
        // An empty filesystem label falls back to the partition label; subvolumes share one.
        assert_eq!(nvme.partitions[0].label.as_deref(), Some("EFI"));
        assert_eq!(nvme.partitions[1].label.as_deref(), Some("Arch"));
        assert_eq!(nvme.partitions[2].label.as_deref(), Some("Arch"));

        // Mountpoints on one filesystem share its capacity.
        assert_eq!(nvme.used_bytes, 50_060_000_000);
        assert_eq!(nvme.total_bytes, 101_000_000_000);
        assert_eq!(nvme.percent, 49);
    }

    #[test]
    fn parse_diskstats_reads_sectors_and_io_ticks_and_skips_short_lines() {
        let stats = parse_diskstats(concat!(
            " 259 0 nvme0n1 395699 24119 35287792 311949 3303922 95000 192963953 5128467 0 650579 5657309",
            " 234991 0 1217708888 76592 58856 140300\n",
            "   8 0 sda 10 0 20 0 30 0 40 0 0 50 0\n",
            "   8 1 sda1 1 2 3\n",
        ));
        assert_eq!(stats.len(), 2);
        assert_eq!(stats["nvme0n1"], [35_287_792, 192_963_953, 650_579]);
        assert_eq!(stats["sda"], [20, 40, 50]);
    }

    #[test]
    fn io_rates_are_per_second_clamped_and_zero_without_a_valid_delta() {
        // (label, prev, current, elapsed seconds, expected)
        type Row<'a> = (&'a str, Option<[u64; 3]>, [u64; 3], f64, (u64, u64, u8));
        let cases: [Row; 6] = [
            ("per second", Some([0, 0, 0]), [2, 4, 500], 1.0, (1024, 2048, 50)),
            ("over two seconds", Some([0, 0, 0]), [2, 4, 500], 2.0, (512, 1024, 25)),
            ("busy is clamped", Some([0, 0, 0]), [0, 0, 1500], 1.0, (0, 0, 100)),
            ("a counter going backwards reads zero", Some([100, 100, 100]), [2, 4, 50], 1.0, (0, 0, 0)),
            ("a new device has no delta", None, [2, 4, 500], 1.0, (0, 0, 0)),
            ("zero elapsed time has no rate", Some([0, 0, 0]), [2, 4, 500], 0.0, (0, 0, 0)),
        ];
        for (label, prev, current, elapsed, expected) in cases {
            let prev = prev.map(|c| ("sda".to_string(), c)).into_iter().collect();
            let current = [("sda".to_string(), current)].into();
            assert_eq!(io_rates(&prev, &current, "sda", elapsed), expected, "{label}");
        }
    }

    #[test]
    fn an_lsblk_refresh_keeps_each_disks_io_rates() {
        let mut old = parse_lsblk(SAMPLE_LSBLK).unwrap();
        (old[0].read_bytes_sec, old[0].write_bytes_sec, old[0].busy_percent) = (1, 2, 3);
        let mut fresh = parse_lsblk(SAMPLE_LSBLK).unwrap();
        keep_io_rates(&old, &mut fresh);
        assert_eq!(fresh, old);
    }
}
