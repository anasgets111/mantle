//! Screens and changes to them, parsed to numbers so no text from Lua, a file or a monitor's EDID
//! reaches a compositor command.

use std::fmt;

use serde::{Deserialize, Serialize};
use shared::state::outputs::OutputSettings;

/// Scales `set` and the kept file accept.
const SCALES: std::ops::RangeInclusive<f64> = 0.25..=10.0;
/// Millihertz between two spellings of one mode. 59.94 and 60 Hz are two modes.
const SAME_REFRESH: u32 = 10;
/// Between two readings of one scale: Wayland sends 256ths.
const SAME_SCALE: f64 = 0.005;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    /// Millihertz, as every compositor counts it.
    pub refresh: u32,
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}", self.width, self.height)?;
        // A virtual screen may have none.
        if self.refresh > 0 { write!(f, "@{}.{:03}", self.refresh / 1000, self.refresh % 1000) } else { Ok(()) }
    }
}

impl Mode {
    /// `WxH` or `WxH@HZ`, digits only; the refresh is `None` when left out.
    pub fn parse(text: &str) -> Option<(u32, u32, Option<u32>)> {
        let number = |text: &str| {
            let digits = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
            digits.then(|| text.parse::<u32>().ok()).flatten().filter(|n| (1..=65_535).contains(n))
        };
        let (size, refresh) = text.split_once('@').map_or((text, None), |(size, refresh)| (size, Some(refresh)));
        let (width, height) = size.split_once('x')?;
        let refresh = match refresh {
            None => None,
            Some(refresh) => {
                let (hertz, decimals) = refresh.split_once('.').unwrap_or((refresh, "0"));
                let digits = (1..=3).contains(&decimals.len()) && decimals.bytes().all(|b| b.is_ascii_digit());
                let thousandths = digits.then(|| format!("{decimals:0<3}").parse::<u32>().ok()).flatten()?;
                Some(number(hertz)? * 1000 + thousandths)
            }
        };
        Some((number(width)?, number(height)?, refresh))
    }

    /// A virtual screen may name a refresh one time and none the next.
    pub fn same(self, other: Mode) -> bool {
        self.within(other, if self.refresh == 0 || other.refresh == 0 { u32::MAX } else { SAME_REFRESH })
    }

    fn within(self, other: Mode, millihertz: u32) -> bool {
        (self.width, self.height) == (other.width, other.height) && self.refresh.abs_diff(other.refresh) <= millihertz
    }
}

/// One connected screen as its compositor reports it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Head {
    pub name: String,
    pub description: String,
    pub make: String,
    pub model: String,
    pub serial: String,
    /// Off by configuration when `false`; a blanked screen is still enabled.
    pub enabled: bool,
    pub modes: Vec<Mode>,
    /// The mode in use, or the last one a disabled screen had.
    pub mode: Option<Mode>,
    pub scale: f64,
    pub power: Option<bool>,
}

impl Head {
    /// A serial of zeros or `Unknown` is a panel that has none.
    fn has_serial(&self) -> bool {
        !self.serial.eq_ignore_ascii_case("unknown") && self.serial.chars().any(|c| !"0x ".contains(c))
    }

    pub fn same_monitor(&self, other: &Head) -> bool {
        (&self.make, &self.model, &self.serial) == (&other.make, &other.model, &other.serial)
    }

    /// Whether make, model and serial name this screen alone.
    fn unique(&self, all: &[Head]) -> bool {
        self.has_serial() && all.iter().filter(|other| other.same_monitor(self)).count() < 2
    }

    /// What the kept file calls this screen: make, model and serial, or the connector when those do not
    /// name it alone.
    pub fn id(&self, all: &[Head]) -> String {
        if self.unique(all) { format!("{} {} {}", self.make, self.model, self.serial) } else { self.name.clone() }
    }
}

/// Which monitor a debt is about, for as long as the compositor runs. Unlike [`Head::id`] it does not
/// change when a twin comes or goes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Monitor {
    connector: String,
    make: String,
    model: String,
    serial: String,
    /// Known apart from every other so far, so it may be looked for on another connector.
    unique: bool,
}

impl Monitor {
    pub fn of(head: &Head, all: &[Head]) -> Self {
        Self {
            connector: head.name.clone(),
            make: head.make.clone(),
            model: head.model.clone(),
            serial: head.serial.clone(),
            unique: head.unique(all),
        }
    }

    pub fn connector(&self) -> &str {
        &self.connector
    }

    /// Goes along when the monitor moves to another connector. For each new list, before [`Self::find`].
    pub fn follow(&mut self, heads: &[Head]) {
        let same = |head: &&Head| (&head.make, &head.model, &head.serial) == (&self.make, &self.model, &self.serial);
        let here = heads.iter().filter(same).find(|head| head.name == self.connector);
        let moved = heads.iter().filter(same).find(|_| self.unique);
        if let Some(head) = here.or(moved) {
            self.unique &= head.unique(heads);
            self.connector.clone_from(&head.name);
        }
    }

    pub fn is(&self, head: &Head) -> bool {
        (&*head.name, &*head.make, &*head.model, &*head.serial)
            == (&*self.connector, &*self.make, &*self.model, &*self.serial)
    }

    pub fn find<'a>(&self, heads: &'a [Head]) -> Option<&'a Head> {
        heads.iter().find(|head| self.is(head))
    }
}

/// A checked change; `None` leaves the setting alone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Change {
    pub mode: Option<Mode>,
    pub scale: Option<f64>,
    pub enabled: Option<bool>,
}

impl Change {
    /// `settings` against what `head` offers. The error is for the user.
    pub fn resolve(head: &Head, settings: &OutputSettings) -> Result<Change, String> {
        let mode = settings.mode.as_deref().map(|text| {
            let parsed = Mode::parse(text).ok_or_else(|| format!("{text:?} is not a mode like \"1920x1080@60\""))?;
            offered(head, parsed).ok_or_else(|| format!("{} has no mode {text:?}", head.name))
        });
        if let Some(scale) = settings.scale.filter(|scale| !SCALES.contains(scale)) {
            return Err(format!("scale {scale} is not between {} and {}", SCALES.start(), SCALES.end()));
        }
        Ok(Change { mode: mode.transpose()?, scale: settings.scale, enabled: settings.enabled })
    }

    /// Whether `settings` could suit some screen, for a file read before its screen is there.
    pub fn check(settings: &OutputSettings) -> Result<(), String> {
        // A screen listing no modes takes any well-formed one.
        Change::resolve(&Head::default(), settings).map(drop)
    }

    /// Whether `head` already is this way. An off screen has no mode or scale to compare.
    pub fn holds(&self, head: &Head) -> bool {
        self.enabled.is_none_or(|enabled| enabled == head.enabled)
            && (self.enabled == Some(false) || self.mode_holds(head) && self.scale_holds(head))
    }

    pub fn mode_holds(&self, head: &Head) -> bool {
        self.mode.is_none_or(|mode| head.mode.is_some_and(|now| now.same(mode)))
    }

    pub fn scale_holds(&self, head: &Head) -> bool {
        self.scale.is_none_or(|scale| (head.scale - scale).abs() <= SAME_SCALE)
    }

    /// `head`'s present value for each setting `self` has.
    pub fn now_on(self, head: &Head) -> Change {
        Change {
            mode: self.mode.and(head.mode),
            scale: self.scale.map(|_| head.scale),
            enabled: self.enabled.map(|_| head.enabled),
        }
    }

    /// `self`, with what it lacks taken from `other`.
    pub fn or(self, other: Change) -> Change {
        Change {
            mode: self.mode.or(other.mode),
            scale: self.scale.or(other.scale),
            enabled: self.enabled.or(other.enabled),
        }
    }

    /// `self` without the settings `other` has.
    pub fn without(self, other: Change) -> Change {
        Change {
            mode: self.mode.filter(|_| other.mode.is_none()),
            scale: self.scale.filter(|_| other.scale.is_none()),
            enabled: self.enabled.filter(|_| other.enabled.is_none()),
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == Change::default()
    }

    pub fn settings(&self) -> OutputSettings {
        OutputSettings { mode: self.mode.map(|mode| mode.to_string()), scale: self.scale, enabled: self.enabled }
    }
}

/// What became of one request to change screens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The compositor processed it. Not that it did as asked: niri and Hyprland answer `ok` to anything.
    Handled,
    Refused,
    /// The screens had changed under it.
    Stale,
}

/// The listed mode nearest the asked refresh, within half a hertz; the fastest when none was asked. A
/// virtual screen lists at most the mode it has, says nothing of who made it, and takes any.
fn offered(head: &Head, (width, height, refresh): (u32, u32, Option<u32>)) -> Option<Mode> {
    let sized = head.modes.iter().copied().filter(|mode| (mode.width, mode.height) == (width, height));
    let listed = match refresh {
        None => sized.max_by_key(|mode| mode.refresh),
        Some(refresh) => sized
            .min_by_key(|mode| mode.refresh.abs_diff(refresh))
            .filter(|mode| mode.within(Mode { width, height, refresh }, 500)),
    };
    let named = [&head.make, &head.model, &head.serial].iter().any(|part| !part.is_empty());
    let any = head.modes.len() < 2 && !named;
    listed.or_else(|| any.then_some(Mode { width, height, refresh: refresh.unwrap_or(60_000) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn mode(width: u32, height: u32, refresh: u32) -> Mode {
        Mode { width, height, refresh }
    }

    fn head() -> Head {
        Head {
            name: "DP-1".into(),
            modes: vec![mode(2560, 1440, 59_951), mode(2560, 1440, 143_998), mode(1920, 1080, 60_000)],
            mode: Some(mode(2560, 1440, 59_951)),
            scale: 1.0,
            enabled: true,
            ..Head::default()
        }
    }

    fn with_mode(text: &str) -> OutputSettings {
        OutputSettings { mode: Some(text.into()), ..OutputSettings::default() }
    }

    #[test]
    fn a_mode_resolves_to_one_the_screen_offers_and_prints_as_listed() {
        for (text, expected) in [
            ("2560x1440", Some("2560x1440@143.998")),
            ("2560x1440@144", Some("2560x1440@143.998")),
            ("2560x1440@60", Some("2560x1440@59.951")),
            ("2560x1440@59.951", Some("2560x1440@59.951")),
            ("1920x1080@60.0", Some("1920x1080@60.000")),
            ("2560x1440@100", None),
            ("800x600", None),
        ] {
            let got = Change::resolve(&head(), &with_mode(text)).ok().and_then(|change| change.mode);
            assert_eq!(got.map(|mode| mode.to_string()).as_deref(), expected, "{text}");
        }
        let one = Head { modes: vec![mode(1280, 720, 0)], ..head() };
        let any = |head: &Head, text: &str| Change::resolve(head, &with_mode(text)).ok().and_then(|change| change.mode);
        assert_eq!(any(&one, "1234x567"), Some(mode(1234, 567, 60_000)));
        assert_eq!(any(&one, &one.modes[0].to_string()), Some(one.modes[0]), "its own mode survives the journal");
        assert_eq!(any(&Head { modes: head().modes[..2].to_vec(), ..head() }, "800x600"), None);
        let laptop = Head { model: "Panel".into(), ..one };
        assert_eq!(any(&laptop, "1234x567"), None, "a real screen with one mode has only that one");
    }

    #[test]
    fn text_that_is_not_a_mode_or_a_scale_out_of_range_is_refused() {
        let hostile = "banana||x|1920x|0x0|-1920x1080|+1920x1080|1920x1080@|1920x1080@60.|1920x1080@60.0001|1920x1080@6e1|\
            1920x1080@0|99999x99999|1920x1080\" }) os.execute(\"id\") --|1920x1080; exec id|1920x1080@60\nexec id|\u{661}x\u{661}";
        for text in hostile.split('|') {
            assert!(Change::check(&with_mode(text)).is_err(), "{text:?}");
        }
        for scale in [0.0, 0.24, 0.25, 10.0, 10.1, -1.0, f64::NAN, f64::INFINITY] {
            let settings = OutputSettings { scale: Some(scale), ..OutputSettings::default() };
            assert_eq!(Change::check(&settings).is_ok(), [0.25, 10.0].contains(&scale), "{scale}");
        }
    }

    #[test]
    fn a_change_holds_only_for_two_readings_of_one_setting() {
        let scale = |scale| Change { scale: Some(scale), ..Change::default() };
        assert!(scale(1.0045).holds(&head()) && !scale(1.006).holds(&head()));
        let refresh = |refresh| Change { mode: Some(mode(2560, 1440, refresh)), ..Change::default() };
        assert!(refresh(59_961).holds(&head()) && !refresh(59_962).holds(&head()));
        let unnamed = Head { mode: Some(mode(2560, 1440, 0)), ..head() };
        assert!(refresh(0).holds(&head()) && refresh(59_951).holds(&unnamed), "a virtual screen's");
        assert!(!Change { mode: Some(mode(2560, 1080, 59_951)), ..Change::default() }.holds(&head()));
        let off = Change { enabled: Some(false), ..refresh(143_998) };
        assert!(!off.holds(&head()));
        assert!(off.holds(&Head { enabled: false, ..head() }), "a screen that is off has no mode to compare");
        assert!(!Change { enabled: Some(true), ..Change::default() }.holds(&Head { enabled: false, ..head() }));
    }

    #[test]
    fn an_id_is_make_model_serial_only_when_the_serial_tells_screens_apart() {
        let named = |name: &str, serial: &str| Head {
            name: name.into(),
            make: "Dell".into(),
            model: "U2720Q".into(),
            serial: serial.into(),
            ..Head::default()
        };
        let one = named("DP-1", "ABC123");
        assert_eq!(one.id(std::slice::from_ref(&one)), "Dell U2720Q ABC123");
        let twins = [one, named("DP-2", "ABC123")];
        assert_eq!([twins[0].id(&twins), twins[1].id(&twins)], ["DP-1", "DP-2"]);
        for serial in ["", "Unknown", "unknown", "0", "0x00000000"] {
            assert_eq!(named("eDP-1", serial).id(&[]), "eDP-1", "{serial:?}");
        }
    }

    #[test]
    fn a_debt_finds_its_monitor_and_never_a_twin_or_a_stranger() {
        let named = |name: &str, serial: &str| Head { name: name.into(), serial: serial.into(), ..Head::default() };
        let found = |debt: &mut Monitor, heads: &[Head]| {
            debt.follow(heads);
            debt.find(heads).map(|head| head.name.clone())
        };
        let alone = [named("DP-1", "S1")];
        let mut debt = Monitor::of(&alone[0], &alone);
        let on = |name: &str| Some(name.to_string());
        assert_eq!(found(&mut debt, &[named("DP-1", "S2"), named("DP-3", "S1")]), on("DP-3"));
        assert_eq!(found(&mut debt, &[]), None);
        assert_eq!(found(&mut debt, &[named("DP-1", "S1"), named("DP-3", "S1")]), on("DP-3"), "a twin came");
        assert_eq!(found(&mut debt, &alone), None, "and stayed");
        let twins = [named("DP-1", "S1"), named("DP-2", "S1")];
        assert_eq!(found(&mut Monitor::of(&twins[0], &twins), &twins[1..]), None, "its twin is still there");
        let panel = [named("eDP-1", "")];
        let mut debt = Monitor::of(&panel[0], &panel);
        assert_eq!(found(&mut debt, &[named("eDP-2", "")]), None, "no serial, so only its connector");
        assert_eq!(found(&mut debt, &panel), on("eDP-1"));
    }
}
