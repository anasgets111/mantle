//! `temp_cores`/`temp_gpu` source `/sys/class/hwmon/`, resolving chips by name preference
//! (ADR-0035).

use std::path::{Path, PathBuf};

use shared::state::sysinfo::TempSource;

use super::super::read_attr;

/// Converts milli-Celsius to whole Celsius, rounding half away from zero. Plain division makes
/// `-500 / 1000 == 0`, silently reporting `0°C` instead of `-1°C`.
fn round_milli_c(milli_c: i64) -> i64 {
    if milli_c >= 0 { (milli_c + 500) / 1000 } else { (milli_c - 500) / 1000 }
}

/// Resolves the first `hwmon_root` chip whose `name` matches `preference`, trying that list in
/// order (ADR-0035); preference order beats directory order. Each chip's `name` is read at most
/// once.
pub fn resolve_chip(hwmon_root: &Path, preference: &[&str]) -> Option<PathBuf> {
    let mut best: Option<(usize, PathBuf)> = None;
    for entry in std::fs::read_dir(hwmon_root).ok()?.flatten() {
        let dir = entry.path();
        let Some(name) = read_attr(&dir, "name") else { continue };
        let Some(rank) = preference.iter().position(|wanted| *wanted == name) else { continue };
        if rank == 0 {
            return Some(dir);
        }
        if best.as_ref().is_none_or(|(best_rank, _)| rank < *best_rank) {
            best = Some((rank, dir));
        }
    }
    best.map(|(_, dir)| dir)
}

/// `tempN_input` paths whose paired `tempN_label` matches `Core \d+` (coretemp) or `Tccd\d+`
/// (k10temp), sorted by that index. Excludes package aggregates (`Package id N`, `Tctl`) and
/// unlabeled sensors.
fn core_inputs(chip_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(chip_dir) else {
        return Vec::new();
    };

    let mut cores: Vec<(u32, PathBuf)> = Vec::new();
    for entry in entries.filter_map(|e| e.ok()) {
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else { continue };
        let Some(rest) = file_name.strip_suffix("_input") else { continue };
        let Some(label) = read_attr(chip_dir, &format!("{rest}_label")) else { continue };
        // `^(Core |Tccd)(\d+)$` without the regex. The digit check is what keeps `parse` from
        // accepting the leading `+` that `\d+` rejects; an empty remainder fails `parse` on its own.
        let Some(core_index) = label
            .strip_prefix("Core ")
            .or_else(|| label.strip_prefix("Tccd"))
            .filter(|index| index.chars().all(|c| c.is_ascii_digit()))
            .and_then(|index| index.parse::<u32>().ok())
        else {
            continue;
        };
        cores.push((core_index, entry.path()));
    }
    cores.sort_by_key(|(core_index, _)| *core_index);
    cores.into_iter().map(|(_, input)| input).collect()
}

/// The lowest-numbered `tempN_input`, regardless of label, for `acpitz`, `Tctl` and `temp_gpu`.
fn primary_input(chip_dir: &Path) -> Option<PathBuf> {
    let lowest = std::fs::read_dir(chip_dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            e.file_name().to_str().and_then(|n| n.strip_suffix("_input")?.strip_prefix("temp")?.parse::<u32>().ok())
        })
        .min()?;
    Some(chip_dir.join(format!("temp{lowest}_input")))
}

/// One `tempN_input` in whole Celsius.
fn read_celsius(input: &Path) -> Option<i64> {
    std::fs::read_to_string(input).ok()?.trim().parse::<i64>().ok().map(round_milli_c)
}

/// Controller-construction preference for `temp_cores` (ADR-0035).
const CPU_TEMP_PREFERENCE: &[&str] = &["k10temp", "coretemp"];
/// Generic ACPI thermal-zone fallback when neither `k10temp` nor `coretemp` exists; every machine
/// has this, and its one sensor becomes a one-element array.
const GENERIC_TEMP_FALLBACK: &str = "acpitz";
/// Controller-construction preference for `temp_gpu` (ADR-0035, ADR-0282).
const GPU_TEMP_PREFERENCE: &[&str] = &["amdgpu", "nouveau", "nvidia", "i915", "xe"];

/// `temp_cores` inputs and their source: a CPU chip's per-core sensors, else its primary one, else
/// `acpitz`'s (ADR-0035); no source without an input. Resolved at startup and again by
/// [`sample_temp_cores`] after a failed read.
pub fn resolve_temp_cores_inputs(hwmon_root: &Path) -> (Option<TempSource>, Vec<PathBuf>) {
    if let Some(chip_dir) = resolve_chip(hwmon_root, CPU_TEMP_PREFERENCE) {
        let cores = core_inputs(&chip_dir);
        // A monolithic Ryzen APU exposes only `Tctl`; one aggregate beats an empty list.
        if cores.is_empty() {
            let primary = primary_input(&chip_dir);
            return (primary.is_some().then_some(TempSource::Package), primary.into_iter().collect());
        }
        let per_ccd = read_attr(&chip_dir, "name").as_deref() == Some("k10temp");
        return (Some(if per_ccd { TempSource::Ccd } else { TempSource::Core }), cores);
    }
    let acpi = resolve_chip(hwmon_root, &[GENERIC_TEMP_FALLBACK]).and_then(|chip_dir| primary_input(&chip_dir));
    (acpi.is_some().then_some(TempSource::Acpi), acpi.into_iter().collect())
}

/// `temp_cores` from resolved inputs; an unreadable one is skipped.
pub fn read_temp_cores(inputs: &[PathBuf]) -> Vec<i64> {
    inputs.iter().filter_map(|input| read_celsius(input)).collect()
}

/// [`read_temp_cores`] and its source, resolving again when no input is known or one failed: a
/// driver reload renumbers `hwmonN`, and a late-loading chip appears after startup. The source is
/// `None` when no input reads.
pub fn sample_temp_cores(
    resolved: &mut (Option<TempSource>, Vec<PathBuf>),
    hwmon_root: &Path,
) -> (Option<TempSource>, Vec<i64>) {
    let mut temps = read_temp_cores(&resolved.1);
    if resolved.1.is_empty() || temps.len() != resolved.1.len() {
        *resolved = resolve_temp_cores_inputs(hwmon_root);
        temps = read_temp_cores(&resolved.1);
    }
    (resolved.0.filter(|_| !temps.is_empty()), temps)
}

/// `temp_gpu` from its resolved input, resolving again when the input is unknown or unreadable;
/// `None` without a readable one (ADR-0035).
pub fn sample_temp_gpu(input: &mut Option<PathBuf>, hwmon_root: &Path) -> Option<i64> {
    if let Some(temp) = input.as_deref().and_then(read_celsius) {
        return Some(temp);
    }
    *input = resolve_gpu_input(hwmon_root);
    input.as_deref().and_then(read_celsius)
}

/// `temp_gpu`'s input (ADR-0035); [`sample_temp_gpu`] resolves it again after a failed read.
pub fn resolve_gpu_input(hwmon_root: &Path) -> Option<PathBuf> {
    resolve_chip(hwmon_root, GPU_TEMP_PREFERENCE).and_then(|chip_dir| primary_input(&chip_dir))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Test-only resolve-and-read convenience; production resolves once and reads per tick.
    fn resolve_and_read_temp_cores(hwmon_root: &Path) -> (Option<TempSource>, Vec<i64>) {
        sample_temp_cores(&mut (None, Vec::new()), hwmon_root)
    }

    /// Builds fake `hwmon_root` chips under `dir`, each with only a `name` file, for
    /// [`resolve_chip`] tests.
    pub(crate) fn write_chip(dir: &Path, dir_name: &str, chip_name: &str) {
        let chip_dir = dir.join(dir_name);
        std::fs::create_dir_all(&chip_dir).unwrap();
        std::fs::write(chip_dir.join("name"), format!("{chip_name}\n")).unwrap();
    }

    /// Writes one `tempN_input`/`tempN_label` pair in milli-Celsius, the real hwmon convention;
    /// values came from this machine's `coretemp`.
    pub(crate) fn write_sensor(chip_dir: &Path, n: u32, label: &str, milli_c: i64) {
        std::fs::write(chip_dir.join(format!("temp{n}_input")), format!("{milli_c}\n")).unwrap();
        std::fs::write(chip_dir.join(format!("temp{n}_label")), format!("{label}\n")).unwrap();
    }

    #[test]
    fn core_inputs_extract_and_sort_by_core_index_not_filename_or_insertion_order() {
        let dir = tempfile::tempdir().unwrap();
        let chip_dir = dir.path().join("hwmon6");
        std::fs::create_dir_all(&chip_dir).unwrap();
        // Captured values are deliberately misordered: temp30/Core 28 and temp6/Core 4 prove
        // sorting uses core index, not filename.
        write_sensor(&chip_dir, 1, "Package id 0", 92000); // excluded: not a per-core sensor
        write_sensor(&chip_dir, 30, "Core 28", 65000);
        write_sensor(&chip_dir, 2, "Core 0", 57000);
        write_sensor(&chip_dir, 6, "Core 4", 78000);

        assert_eq!(read_temp_cores(&core_inputs(&chip_dir)), vec![57, 78, 65]);

        let acpitz = dir.path().join("hwmon1");
        std::fs::create_dir_all(&acpitz).unwrap();
        write_sensor(&acpitz, 1, "", 92000); // unlabeled single zone
        assert_eq!(core_inputs(&acpitz), Vec::<PathBuf>::new());
    }

    #[test]
    fn read_temp_cores_reads_k10temp_ccds_and_falls_back_to_tctl_without_them() {
        let dir = tempfile::tempdir().unwrap();
        write_chip(dir.path(), "hwmon2", "k10temp");
        let chip_dir = dir.path().join("hwmon2");
        write_sensor(&chip_dir, 1, "Tctl", 71000); // excluded: control aggregate
        write_sensor(&chip_dir, 4, "Tccd2", 63000);
        write_sensor(&chip_dir, 3, "Tccd1", 66000);
        assert_eq!(resolve_and_read_temp_cores(dir.path()), (Some(TempSource::Ccd), vec![66, 63]));

        std::fs::remove_file(chip_dir.join("temp3_label")).unwrap();
        std::fs::remove_file(chip_dir.join("temp3_input")).unwrap();
        std::fs::remove_file(chip_dir.join("temp4_label")).unwrap();
        std::fs::remove_file(chip_dir.join("temp4_input")).unwrap();
        assert_eq!(resolve_and_read_temp_cores(dir.path()), (Some(TempSource::Package), vec![71]));

        // Every input failing leaves `temp_cores` empty, so the source goes with it.
        std::fs::write(chip_dir.join("temp1_input"), "garbage\n").unwrap();
        assert_eq!(resolve_and_read_temp_cores(dir.path()), (None, vec![]));

        std::fs::remove_dir_all(&chip_dir).unwrap();
        write_chip(dir.path(), "hwmon0", "acpitz");
        write_sensor(&dir.path().join("hwmon0"), 1, "", 55000);
        let mut resolved = resolve_temp_cores_inputs(dir.path());
        assert_eq!(sample_temp_cores(&mut resolved, dir.path()), (Some(TempSource::Acpi), vec![55]));

        // A driver reload renumbers the chip; the stale input fails and resolution runs again.
        std::fs::rename(dir.path().join("hwmon0"), dir.path().join("hwmon7")).unwrap();
        assert_eq!(sample_temp_cores(&mut resolved, dir.path()), (Some(TempSource::Acpi), vec![55]));
    }
}
