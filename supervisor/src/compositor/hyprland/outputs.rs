//! Screens over Hyprland's sockets. Its wlr-output-management events leave out scale changes, and a
//! change made that way overrides later edits of the user's config, so both directions use IPC.

use std::path::Path;

use serde::Deserialize;

use super::{hyprland_command, lua_escape, read};
use crate::capabilities::outputs::{Change, Head, Mode};
use crate::compositor::plain_connector;

/// The `j/monitors all` fields used here.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Monitor {
    name: String,
    description: String,
    make: String,
    model: String,
    serial: String,
    width: u32,
    height: u32,
    refresh_rate: f64,
    x: i32,
    y: i32,
    scale: f64,
    transform: u8,
    dpms_status: bool,
    disabled: bool,
    #[serde(default)]
    current_format: String,
    #[serde(default)]
    available_modes: Vec<String>,
    #[serde(default)]
    color_management_preset: String,
    id: i64,
    /// The mirrored monitor's `id`, or `"none"`.
    #[serde(default)]
    mirror_of: String,
    sdr_brightness: Option<f64>,
    sdr_saturation: Option<f64>,
    sdr_min_luminance: Option<f64>,
    sdr_max_luminance: Option<f64>,
}

/// `2560x1440@143.99Hz`; Hyprland prints two decimals.
fn listed_mode(text: &str) -> Option<Mode> {
    let (width, height, refresh) = Mode::parse(text.strip_suffix("Hz")?)?;
    Some(Mode { width, height, refresh: refresh? })
}

fn millihertz(hertz: f64) -> u32 {
    (hertz * 1000.0).round() as u32
}

impl Monitor {
    fn head(&self) -> Head {
        let modes: Vec<Mode> = self.available_modes.iter().filter_map(|text| listed_mode(text)).collect();
        let exact = Mode { width: self.width, height: self.height, refresh: millihertz(self.refresh_rate) };
        // Spelled as in the list, so a config can compare the two.
        let same = |mode: &&Mode| {
            (mode.width, mode.height) == (exact.width, exact.height) && mode.refresh.abs_diff(exact.refresh) <= 10
        };
        let mode = Some(modes.iter().find(same).copied().unwrap_or(exact)).filter(|mode| mode.width > 0);
        Head {
            name: self.name.clone(),
            description: self.description.clone(),
            make: self.make.clone(),
            model: self.model.clone(),
            serial: self.serial.clone(),
            enabled: !self.disabled,
            modes,
            mode,
            scale: self.scale,
            power: Some(self.dpms_status),
        }
    }

    /// Whether automatic placement put it here. Leaving the position out then keeps what a rule of this name
    /// says, `auto-left` included, and without one it stays automatic. Hyprland puts pinned screens first and
    /// each other one right of all before it, so pinning one would move its neighbours.
    /// ponytail: no reply says which screens are pinned. One pinned by `desc:` right where automatic placement
    /// would have it, between two others, moves to the right end until the next config reload.
    fn placed(&self, all: &[Monitor]) -> bool {
        // Where Hyprland says a monitor is that it never placed.
        if (self.x, self.y) == (-1, -1) {
            return true;
        }
        let right = |other: &Monitor| {
            let width = if other.transform % 2 == 1 { other.height } else { other.width };
            other.x + (f64::from(width) / other.scale).round() as i32
        };
        let arranged =
            |other: &&Monitor| !other.disabled && other.mirror_of.parse::<i64>().is_err() && other.id != self.id;
        let earlier = all.iter().take_while(|other| other.id != self.id).filter(arranged);
        let edge = all.iter().filter(arranged).map(right).filter(|right| *right <= self.x).max().unwrap_or(0);
        // ponytail: the first of several is pinned at 0x0, which moves nothing now but outlives a replug. Left out,
        // one pinned there by `desc:` would jump to the right end, and that layout is common.
        let first = self.x == 0 && all.iter().any(|other| arranged(&other));
        (self.x, self.y) == (edge.max(0), 0) && !first && earlier.map(right).all(|right| right <= self.x)
    }

    /// `hl.monitor` merges into a rule with the same `output`, but replaces one the user wrote with
    /// `desc:` or as a catch-all, so the rest of the screen's settings go along.
    /// ponytail: `reserved`, `vrr`, `icc`, `sdr_eotf`, `supports_*` and the HDR luminance fields are in no reply (`vrr`
    /// only as on or off now, not as the rule). They are lost there until the next config reload, an undo
    /// included.
    fn rule(&self, change: Change, all: &[Monitor]) -> Option<String> {
        if !plain_connector(&self.name) {
            return None;
        }
        let name = lua_escape(&self.name);
        if change.enabled == Some(false) {
            return Some(format!(r#"hl.monitor({{ output = "{name}", disabled = true }})"#));
        }
        let head = self.head();
        let mode = change.mode.or(head.mode).map(|mode| format!(r#", mode = "{mode}""#)).unwrap_or_default();
        let scale = change.scale.unwrap_or(head.scale);
        // Left out unless asked for: the user's config may be turning the screen off right now.
        let on = if change.enabled.is_some() { ", disabled = false" } else { "" };
        let deep = if self.current_format.contains("2101010") { ", bitdepth = 10" } else { "" };
        let preset = &self.color_management_preset;
        let known = !preset.is_empty() && preset != "srgb" && preset.bytes().all(|b| b.is_ascii_alphanumeric());
        let preset = if known { format!(r#", cm = "{preset}""#) } else { String::new() };
        let mirrored = all.iter().find(|other| other.id.to_string() == self.mirror_of && plain_connector(&other.name));
        let mirror = mirrored.map(|other| format!(r#", mirror = "{}""#, other.name)).unwrap_or_default();
        let sdr = [
            ("sdrbrightness", self.sdr_brightness),
            ("sdrsaturation", self.sdr_saturation),
            ("sdr_min_luminance", self.sdr_min_luminance),
            ("sdr_max_luminance", self.sdr_max_luminance),
        ];
        let sdr: String =
            sdr.iter().filter_map(|(field, value)| Some(format!(", {field} = {}", value.as_ref()?))).collect();
        let position =
            if self.placed(all) { String::new() } else { format!(r#", position = "{}x{}""#, self.x, self.y) };
        Some(format!(
            r#"hl.monitor({{ output = "{name}"{on}{mode}{position}, scale = {scale}, transform = {}{deep}{preset}{mirror}{sdr} }})"#,
            self.transform
        ))
    }
}

/// `None` keeps the last list. The placeholder Hyprland adds while every screen is off is not a screen.
pub(super) fn read_heads(socket_path: &Path) -> Option<Vec<Head>> {
    let monitors: Vec<Monitor> = read(socket_path, "monitors all")?;
    Some(monitors.iter().filter(|monitor| monitor.name != "FALLBACK").map(Monitor::head).collect())
}

/// Every rule in one `eval`, so Hyprland arranges the screens once. `false` when it took none.
pub(super) fn apply(socket_path: &Path, changes: &[(String, Change)]) -> bool {
    let Some(monitors) = read::<Vec<Monitor>>(socket_path, "monitors all") else { return false };
    let named = |name: &String| monitors.iter().find(|monitor| monitor.name == *name);
    let rules = changes.iter().filter_map(|(name, change)| named(name)?.rule(*change, &monitors));
    let rules: Vec<String> = rules.collect();
    !rules.is_empty() && hyprland_command(socket_path, &format!("eval {}", rules.join(" ")), "outputs")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trimmed from `hyprctl -j monitors all` on 0.57.2.
    fn json() -> serde_json::Value {
        serde_json::json!({
            "id": 0, "name": "DP-1", "description": "Dell Inc. DELL U2720Q ABC", "make": "Dell Inc.",
            "model": "DELL U2720Q", "serial": "ABC", "width": 2560, "height": 1440, "refreshRate": 143.99800,
            "x": 1920, "y": -10, "scale": 1.25, "transform": 1, "dpmsStatus": true, "disabled": false,
            "currentFormat": "XRGB8888", "colorManagementPreset": "srgb",
            "availableModes": ["2560x1440@144.00Hz", "2560x1440@59.95Hz", "junk"]
        })
    }

    fn monitor(edit: impl FnOnce(&mut serde_json::Value)) -> Monitor {
        let mut json = json();
        edit(&mut json);
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn a_monitor_reads_with_its_mode_spelled_as_listed() {
        let head = monitor(|_| {}).head();
        assert_eq!(
            head.modes.iter().map(Mode::to_string).collect::<Vec<_>>(),
            ["2560x1440@144.000", "2560x1440@59.950"]
        );
        assert_eq!(head.mode, Some(head.modes[0]));
        assert_eq!((head.enabled, head.scale, head.power), (true, 1.25, Some(true)));
        let custom = monitor(|json| json["refreshRate"] = 75.0.into()).head();
        assert_eq!(custom.mode.unwrap().to_string(), "2560x1440@75.000");
        assert_eq!(monitor(|json| json["width"] = 0.into()).head().mode, None);
    }

    #[test]
    fn a_rule_carries_the_settings_it_would_otherwise_reset() {
        let scale = Change { scale: Some(1.5), ..Change::default() };
        assert_eq!(
            monitor(|_| {}).rule(scale, &[]).unwrap(),
            r#"hl.monitor({ output = "DP-1", mode = "2560x1440@144.000", position = "1920x-10", scale = 1.5, transform = 1 })"#
        );
        let hdr = monitor(|json| {
            json["currentFormat"] = "XRGB2101010".into();
            json["colorManagementPreset"] = "hdr".into();
        });
        assert!(hdr.rule(scale, &[]).unwrap().ends_with(r#"transform = 1, bitdepth = 10, cm = "hdr" })"#));
        let on = Change { enabled: Some(true), ..Change::default() };
        assert!(hdr.rule(on, &[]).unwrap().contains(r#""DP-1", disabled = false, mode"#));
        let off = Change { enabled: Some(false), ..Change::default() };
        assert_eq!(hdr.rule(off, &[]).unwrap(), r#"hl.monitor({ output = "DP-1", disabled = true })"#);
    }

    /// Hyprland puts every pinned screen first and the rest right of all of them, so pinning one of two
    /// automatic screens moves the other.
    #[test]
    fn a_screen_placed_automatically_is_not_pinned() {
        let at = |id: i64, x: i32, width: i32, scale: f64| {
            monitor(|json| {
                (json["id"], json["name"], json["x"], json["y"]) =
                    (id.into(), format!("DP-{id}").into(), x.into(), 0.into());
                (json["width"], json["scale"], json["transform"]) = (width.into(), scale.into(), 0.into());
            })
        };
        let positions = |all: &[Monitor]| -> Vec<Option<String>> {
            let rules = all.iter().map(|one| one.rule(Change { scale: Some(1.5), ..Change::default() }, all).unwrap());
            rules.map(|rule| Some(rule.split_once("position = \"")?.1.split_once('"')?.0.to_string())).collect()
        };
        let pinned = |at: &str| Some(at.to_string());
        assert_eq!(positions(&[at(1, 0, 2560, 1.25)]), [None], "alone");
        assert_eq!(positions(&[at(1, 0, 2560, 1.25), at(2, 2048, 1920, 1.0)]), [pinned("0x0"), None]);
        let turned = Monitor { height: 1440, transform: 1, ..at(1, 0, 2560, 1.0) };
        assert_eq!(positions(&[turned, at(2, 1440, 1920, 1.0)]), [pinned("0x0"), None], "on its side");
        assert_eq!(positions(&[at(1, 0, 2560, 1.25), at(2, 2050, 1920, 1.0)]), [pinned("0x0"), pinned("2050x0")]);
        assert_eq!(positions(&[at(1, 1920, 1920, 1.0), at(2, 0, 1920, 1.0)]), [None, pinned("0x0")], "right of a pin");
        assert_eq!(positions(&[at(1, 1000, 1000, 1.0), at(2, 0, 500, 1.0), at(3, 500, 500, 1.0)])[2], pinned("500x0"));
        assert_eq!(
            positions(&[at(1, 0, 1000, 1.0), at(2, 1000, 1000, 1.0), at(3, 2000, 1000, 1.0)])[1..],
            [None, None]
        );
    }

    #[test]
    fn the_placeholder_is_no_screen_and_every_change_goes_in_one_command() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".socket.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let named = |name: &str| json().to_string().replace("DP-1", name);
        let monitors = format!("[{},{},{}]", named("DP-1"), named("DP-2"), named("FALLBACK"));
        let server = std::thread::spawn(move || {
            [(); 3].map(|()| {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0; 1024];
                let read = std::io::Read::read(&mut stream, &mut request).unwrap();
                std::io::Write::write_all(&mut stream, monitors.as_bytes()).unwrap();
                String::from_utf8_lossy(&request[..read]).into_owned()
            })
        });
        let names: Vec<_> = read_heads(&path).unwrap().into_iter().map(|head| head.name).collect();
        assert_eq!(names, ["DP-1", "DP-2"]);
        let off = Change { enabled: Some(false), ..Change::default() };
        assert!(
            !apply(&path, &[("DP-2".into(), off), ("gone".into(), off), ("DP-1".into(), off)]),
            "the reply is not `ok`"
        );
        let rule = |name| format!(r#"hl.monitor({{ output = "{name}", disabled = true }})"#);
        let [first, second, third] = server.join().unwrap();
        assert_eq!([first, second], ["j/monitors all"; 2]);
        assert_eq!(third, format!("eval {} {}", rule("DP-2"), rule("DP-1")));
    }

    #[test]
    fn nothing_a_monitor_reports_becomes_lua() {
        let scale = Change { scale: Some(1.5), ..Change::default() };
        for name in ["X\" }) os.execute(\"id\") --", "a\\", "a b", "a\nb", ""] {
            assert_eq!(monitor(|json| json["name"] = name.into()).rule(scale, &[]), None, "{name:?}");
        }
        let hostile = "x\" }) os.execute(\"id\") --";
        let rule = monitor(|json| {
            for field in ["description", "make", "model", "serial", "colorManagementPreset", "currentFormat"] {
                json[field] = hostile.into();
            }
        });
        assert_eq!(rule.rule(scale, &[]), monitor(|_| {}).rule(scale, &[]));
    }

    #[test]
    fn a_mirror_the_sdr_fields_and_an_unplaced_screen_survive_a_rule() {
        let tuned = monitor(|json| {
            for (field, value) in [("sdrBrightness", 1.2), ("sdrSaturation", 0.9), ("sdrMinLuminance", 0.005)] {
                json[field] = value.into();
            }
            json["sdrMaxLuminance"] = 250.into();
            json["mirrorOf"] = "7".into();
        });
        let named = |id: i64, name: &str| monitor(|json| (json["id"], json["name"]) = (id.into(), name.into()));
        let scale = Change { scale: Some(1.5), ..Change::default() };
        assert!(!tuned.rule(scale, &[named(7, "a\" b")]).unwrap().contains("mirror"));
        let rule = tuned.rule(scale, &[named(8, "DP-3"), named(7, "eDP-1")]).unwrap();
        for part in [
            "sdrbrightness = 1.2",
            "sdrsaturation = 0.9",
            "sdr_min_luminance = 0.005",
            "sdr_max_luminance = 250",
            r#"mirror = "eDP-1""#,
        ] {
            assert!(rule.contains(part), "{part} missing from {rule}");
        }
        let unlisted = Mode { width: 1000, height: 700, refresh: 75_000 };
        let rule = tuned.rule(Change { mode: Some(unlisted), ..Change::default() }, &[]).unwrap();
        assert!(rule.contains(r#"mode = "1000x700@75.000""#), "{rule}");
        let never_on =
            monitor(|json| (json["x"], json["y"], json["disabled"]) = ((-1).into(), (-1).into(), true.into()));
        let rule = never_on.rule(Change { enabled: Some(true), ..Change::default() }, &[]).unwrap();
        assert!(!rule.contains("position"), "{rule}");
    }
}
