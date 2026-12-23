//! The countdown, undo, keep and re-apply rules, as a state machine over events and time. It owns no
//! thread or socket; [`Screens`] is the compositor.
//!
//! Every event ends in [`Engine::step`], which works out what each connected screen should be and sends
//! what differs. Two things hold whatever the compositor, the user and the cables do:
//!
//! - An undo is owed while the screen shows what the unconfirmed change asked for. It ends when the screen
//!   is read in its old state after the undo was answered, or shows something else, which is then someone
//!   else's change. After [`GIVE_UP`] it ends with an `error`.
//! - Nothing Mantle turned off or blanked leaves only dark screens, unless blanking them all was the
//!   request. That is judged from the screens as they are, not from the kept file.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use shared::action::OutputsAction;
use shared::state::outputs::{OutputEntry, OutputSettings, OutputsPending, OutputsState};
use shared::{debug, info, warn, warn_first};

use super::journal::{Debt, Journal, Ledger};
use super::kept::{self, Kept};
use super::model::{Change, Head, Monitor, Outcome};

/// How long an unconfirmed change stays. Fixed here, not in config: it is what gives back a screen on
/// which nobody can see a config's mistake.
const COUNTDOWN: Duration = Duration::from_secs(15);
/// How long a change may take to show, a compositor's own config reload included. A monitor syncs to a
/// new mode in one to three seconds. A second try waits this long, a third twice as long, and so on.
const SETTLE: Duration = Duration::from_secs(5);
/// How long the old settings must stand after the compositor answered an undo. Its events travel on
/// another socket than its replies.
const PROVEN: Duration = Duration::from_secs(1);
/// How long an undo is tried: at 0, 5, 15, 30 and 50 s.
const GIVE_UP: Duration = Duration::from_secs(60);
/// How often a screen is put back within [`GIVE_UP`] when something keeps changing it.
const ROUNDS: u32 = 3;
/// How far from the scale asked for a compositor's rounding ends up. Hyprland takes the nearest that gives
/// whole logical pixels: on 1920x1080, 1.75 becomes 1.667 and 2.2 becomes 2.
const ROUNDED: f64 = 0.21;
/// [`Engine::wait`] while something may show any moment.
const TICK: Duration = Duration::from_millis(200);

/// What the compositor side does for the engine.
pub trait Screens {
    /// `heads` are every connected screen, `changes` name some of them. [`Event::Done`] answers `ticket`.
    fn apply(&mut self, ticket: u64, heads: &[Head], changes: &[(String, Change)]);
    fn power(&mut self, name: &str, on: bool);
    /// Every screen by the compositor's own switch; `false` where it has none to use.
    fn power_all(&mut self, on: bool) -> bool;
    /// The screens now, on a compositor whose change events are incomplete (Hyprland). An error is a read
    /// that failed: nothing is known then, least of all from those events.
    fn read(&mut self) -> Option<std::io::Result<Vec<Head>>>;
    /// Whether [`Event::Reloaded`] arrives. Without it a kept screen that changed is put back.
    fn announces_reload(&self) -> bool;
}

#[derive(Debug)]
pub enum Event {
    Heads(Vec<Head>),
    /// Something changed, but the event stream does not say what.
    Stale,
    Done(u64, Outcome),
    /// The compositor re-read its own config, which may have reset every screen.
    Reloaded,
    /// The file `keep` writes.
    File(PathBuf),
    Action(OutputsAction),
}

/// One screen's unconfirmed change.
#[derive(Debug, Clone)]
struct Asked {
    monitor: Monitor,
    before: Change,
    want: Change,
    /// An earlier change was still on its way. It may land after this one seems to stand.
    behind: bool,
    /// It has been on screen, so a later difference is someone else's.
    seen: bool,
}

/// Changes on screen that `keep` has not confirmed.
#[derive(Debug, Clone)]
struct Pending {
    asked: Vec<Asked>,
    settle_by: Instant,
    deadline: Instant,
}

/// The last change sent to a connected screen, until it shows and nothing older can still land.
struct Sent {
    change: Change,
    ticket: u64,
    at: Instant,
    tries: u32,
    /// Not again before then.
    next: Instant,
    answered: Option<Instant>,
    outcome: Option<Outcome>,
    /// It has shown, or nobody wants it any more, so when it is needed again that is a new change.
    shown: bool,
}

impl Sent {
    /// Whether what `read` shows is what came of it.
    fn proven(&self, read: Instant) -> bool {
        self.answered.is_some_and(|answered| read >= answered + PROVEN)
    }
}

/// An undo and how it is going.
struct Undo {
    debt: Debt,
    /// The change was never seen, so it may still land: the old state proves nothing before an answer.
    unseen: bool,
    /// The first ticket that carried it to the screen now connected.
    ticket: Option<u64>,
    /// Since when it could be done.
    since: Instant,
}

/// A screen Mantle turned off, with what it was.
struct Dark {
    debt: Debt,
    /// The request that turned it off. One that timed out may still do so, so it is remembered until a
    /// later answer shows what came of it.
    ticket: u64,
    settled: bool,
}

pub struct Engine<S> {
    pub screens: S,
    heads: Vec<Head>,
    /// When [`Screens::read`] last worked, on a compositor that has it.
    read_at: Option<Instant>,
    /// `None` until [`Event::File`], so nothing kept is applied from a file the config replaces.
    path: Option<PathBuf>,
    pending: Option<Pending>,
    undo: Vec<Undo>,
    dark: Vec<Dark>,
    /// Screens `power` blanked while another was lit.
    /// ponytail: not in the journal, so after a crash only an unplug it sees lights them.
    blanked: BTreeSet<String>,
    /// Since when every screen is dark because that was asked for, and which they were.
    asleep: Option<(Instant, Vec<String>)>,
    /// The last lit screen went away and none has lit since.
    lost: bool,
    /// Tries to light a blanked screen, and when the next is due.
    relight: Option<(u32, Instant)>,
    journal: Journal,
    error: Option<String>,
    /// By connector.
    sent: BTreeMap<String, Sent>,
    ticket: u64,
    /// Connectors whose kept settings are put back when they differ, until then.
    due: BTreeMap<String, Instant>,
    /// How often a connector was put back lately, and when last.
    rounds: BTreeMap<String, (u32, Instant)>,
    /// Re-read [`Screens::read`] until then.
    reread_until: Option<Instant>,
}

impl<S: Screens> Engine<S> {
    pub fn new(screens: S, journal: PathBuf, instance: String, now: Instant) -> Self {
        let (journal, ledger) = Journal::recover(journal, instance);
        if !ledger.undo.is_empty() {
            info!("undoing a screen change left unconfirmed when Mantle last stopped");
        }
        let undo = |debt| Undo { debt, unseen: false, ticket: None, since: now };
        Self {
            screens,
            heads: Vec::new(),
            read_at: None,
            path: None,
            pending: None,
            undo: ledger.undo.into_iter().map(undo).collect(),
            dark: ledger.dark.into_iter().map(|debt| Dark { debt, ticket: 0, settled: false }).collect(),
            blanked: BTreeSet::new(),
            asleep: None,
            lost: false,
            relight: None,
            journal,
            error: None,
            sent: BTreeMap::new(),
            ticket: 0,
            due: BTreeMap::new(),
            rounds: BTreeMap::new(),
            reread_until: None,
        }
    }

    /// `None` while the compositor has listed no screens.
    pub fn state(&self, now: Instant) -> Option<OutputsState> {
        if self.heads.is_empty() {
            return None;
        }
        let kept = self.kept();
        // Compositors repeat a mode that differs only in timings.
        let listed = |head: &Head| {
            let mut seen = BTreeSet::new();
            head.modes.iter().filter(|mode| seen.insert(**mode)).map(ToString::to_string).collect()
        };
        let outputs = self.heads.iter().map(|head| OutputEntry {
            name: head.name.clone(),
            description: head.description.clone(),
            enabled: head.enabled,
            modes: listed(head),
            mode: head.mode.filter(|_| head.enabled).map(|mode| mode.to_string()),
            scale: head.enabled.then_some(head.scale),
            power: head.power.filter(|_| head.enabled),
            saved: kept.get(&head.id(&self.heads)).cloned(),
        });
        let pending = self.pending.as_ref().map(|pending| OutputsPending {
            names: pending.asked.iter().map(|asked| asked.monitor.connector().to_string()).collect(),
            seconds_left: pending.deadline.saturating_duration_since(now).as_millis().div_ceil(1000) as u64,
        });
        let late = self.undo.iter().filter(|undo| now >= undo.since + SETTLE && self.payable(&undo.debt));
        let late: Vec<_> = late.map(|undo| undo.debt.monitor.connector()).collect();
        let late = (!late.is_empty()).then(|| format!("{} has not changed back yet; still trying", late.join(", ")));
        let error = self.error.iter().chain(&late).map(String::as_str).collect::<Vec<_>>().join("; ");
        Some(OutputsState { outputs: outputs.collect(), pending, error: Some(error).filter(|error| !error.is_empty()) })
    }

    /// Whether nothing unconfirmed is left that could be undone now.
    pub fn undone(&self) -> bool {
        self.pending.is_none() && !self.undo.iter().any(|undo| self.payable(&undo.debt))
    }

    /// Whether the screen can take its old settings now. One that is off takes a mode only when it lights,
    /// a blanked one would light where a configuration does that, and the last lit one stays on.
    fn payable(&self, debt: &Debt) -> bool {
        let Some(head) = debt.monitor.find(&self.heads) else { return false };
        match debt.back.enabled {
            Some(true) if !head.enabled => true,
            Some(false) => head.enabled && self.heads.iter().any(|other| other.name != head.name && self.stays(other)),
            _ => head.enabled && !self.asleep_where_lighting(head),
        }
    }

    /// A blanked screen that any configuration would light, as on mango.
    /// ponytail: a change to another screen still lights it there; the protocol cannot leave it dark.
    fn asleep_where_lighting(&self, head: &Head) -> bool {
        head.power == Some(false) && !self.screens.announces_reload()
    }

    /// How long until [`Self::tick`] has something to do; `None` until the next event.
    pub fn wait(&self, now: Instant) -> Option<Duration> {
        // A blanked screen shows a reload when it lights, which is an event.
        let watching = |name: &String| self.head(name).is_some_and(|head| head.power != Some(false));
        if self.pending.is_some() || self.reread_until.is_some() || self.due.keys().any(watching) {
            return Some(TICK);
        }
        let stranded = self.stranded();
        let resend =
            (stranded || !self.undone()).then(|| self.sent.values().map(|sent| sent.next)).into_iter().flatten();
        let limits = self.undo.iter().filter(|undo| self.payable(&undo.debt)).map(|undo| undo.since + GIVE_UP);
        let relight = self.relight.filter(|_| stranded).map(|(_, next)| next);
        let next = resend.chain(limits).chain(relight).min()?;
        Some(next.saturating_duration_since(now).max(TICK))
    }

    pub fn handle(&mut self, event: Event, now: Instant) {
        match event {
            Event::Heads(heads) => match self.screens.read() {
                Some(Ok(heads)) => {
                    self.read_at = Some(now);
                    self.observe(heads, now);
                }
                Some(Err(_)) => {
                    self.read_at.get_or_insert(now);
                    self.reread(now);
                }
                None => self.observe(heads, now),
            },
            Event::Stale => self.reread(now),
            Event::Done(ticket, outcome) => {
                for sent in self.sent.values_mut().filter(|sent| sent.ticket == ticket && sent.answered.is_none()) {
                    (sent.answered, sent.outcome) = (Some(now), Some(outcome));
                    if outcome == Outcome::Stale {
                        sent.next = now + TICK * (sent.tries - 1);
                    }
                    self.reread_until = Some(now + SETTLE);
                }
            }
            Event::Reloaded => {
                self.put_back_all(now);
                self.reread(now);
            }
            Event::File(path) => {
                if self.path.as_ref() != Some(&path) {
                    self.path = Some(path);
                    self.put_back_all(now);
                }
            }
            Event::Action(action) => self.act(action, now),
        }
        self.step(now);
    }

    fn act(&mut self, action: OutputsAction, now: Instant) {
        match action {
            OutputsAction::Set { name, settings } => self.error = self.set(&name, &settings, now).err(),
            OutputsAction::Keep => self.error = self.keep(now).err(),
            OutputsAction::Revert => {
                self.error = None;
                self.revert(None, now);
            }
            OutputsAction::Power { name, on } => match self.head(&name) {
                // Lighting the only one left ends the dark, and that turns it on.
                Some(head) if on && !head.enabled => self.asleep = None,
                Some(head) if head.enabled && head.power.is_some() => {
                    if on {
                        self.asleep = None;
                        self.blanked.remove(&name);
                    } else if self.heads.iter().any(|head| head.name != name && self.stays(head)) {
                        self.blanked.insert(name.clone());
                    } else {
                        self.asleep = Some((now, self.enabled()));
                    }
                    self.screens.power(&name, on);
                }
                _ => debug!("power({name:?}, {on}): no such screen, or one this compositor cannot blank alone"),
            },
            OutputsAction::PowerAll { on } => {
                self.blanked.clear();
                // On niri nothing says when they light again, and any input does it.
                let tells = self.heads.iter().any(|head| head.enabled && head.power.is_some());
                self.asleep = (!on && tells).then(|| (now, self.enabled()));
                if !self.screens.power_all(on) {
                    // Not sway's `output *`: it also keeps a screen plugged in later dark.
                    for head in self.heads.iter().filter(|head| head.enabled && head.power.is_some()) {
                        self.screens.power(&head.name, on);
                    }
                }
            }
        }
    }

    pub fn tick(&mut self, now: Instant) {
        if (self.reread_until.is_some() || !self.due.is_empty() || !self.undone())
            && let Some(read) = self.screens.read()
        {
            self.read_at.get_or_insert(now);
            if let Ok(heads) = read {
                self.read_at = Some(now);
                self.observe(heads, now);
            }
        }
        self.reread_until = self.reread_until.filter(|until| now < *until);
        self.step(now);
    }

    fn head(&self, name: &str) -> Option<&Head> {
        self.heads.iter().find(|head| head.name == name)
    }

    fn enabled(&self) -> Vec<String> {
        self.heads.iter().filter(|head| head.enabled).map(|head| head.name.clone()).collect()
    }

    /// Whether `head` shows a picture, as far as it is known and asked for.
    fn lit(&self, head: &Head) -> bool {
        head.enabled && head.power != Some(false) && !self.blanked.contains(&head.name)
    }

    /// Whether `head` is lit and nothing on its way turns it off.
    fn stays(&self, head: &Head) -> bool {
        let sent = self.sent.get(&head.name).and_then(|sent| sent.change.enabled);
        self.lit(head) && sent.or(self.asked(head).and_then(|asked| asked.want.enabled)) != Some(false)
    }

    fn asked(&self, head: &Head) -> Option<&Asked> {
        self.pending.iter().flat_map(|pending| &pending.asked).find(|asked| asked.monitor.is(head))
    }

    /// Whether the user is left in the dark without having asked for it.
    fn stranded(&self) -> bool {
        let lit = self.heads.iter().any(|head| self.lit(head));
        !lit && self.asleep.is_none() && (self.lost || !self.heads.iter().any(|head| head.enabled))
    }

    /// The time up to which the screens are known: events tell at once, reads only when they work.
    fn known(&self, now: Instant) -> Instant {
        self.read_at.unwrap_or(now)
    }

    fn reread(&mut self, now: Instant) {
        self.reread_until = Some(now + SETTLE);
    }

    fn put_back_all(&mut self, now: Instant) {
        self.due = self.heads.iter().map(|head| (head.name.clone(), now + SETTLE)).collect();
    }

    fn observe(&mut self, mut heads: Vec<Head>, now: Instant) {
        heads.sort_by(|a, b| a.name.cmp(&b.name));
        if heads == self.heads {
            return;
        }
        let were_lit: Vec<_> = self.heads.iter().filter(|head| self.lit(head)).map(|head| head.name.clone()).collect();
        let before = std::mem::replace(&mut self.heads, heads);
        let old = |name: &str| before.iter().find(|head| head.name == name);

        let asked = self.pending.iter_mut().flat_map(|pending| &mut pending.asked).map(|asked| &mut asked.monitor);
        let owed = self.undo.iter_mut().map(|undo| &mut undo.debt.monitor);
        for monitor in asked.chain(owed).chain(self.dark.iter_mut().map(|dark| &mut dark.debt.monitor)) {
            monitor.follow(&self.heads);
        }
        self.sent.retain(|name, _| {
            let now = self.heads.iter().find(|head| head.name == *name);
            now.is_some_and(|now| old(name).is_some_and(|old| old.same_monitor(now)))
        });

        let woke = |name: &str| {
            old(name).is_some_and(|old| old.power == Some(false))
                && self.heads.iter().any(|head| head.name == name && head.power == Some(true))
        };
        // One plugged back in comes up lit.
        self.blanked.retain(|name| !woke(name) && self.heads.iter().any(|head| head.name == *name));
        // Someone lit them since. Just after the request they are lit because it has not come through.
        let someone_lit = |(since, names): &(Instant, Vec<String>)| {
            now >= *since + SETTLE && were_lit.iter().any(|name| names.contains(name))
        };
        if self.asleep.as_ref().is_some_and(someone_lit) {
            self.asleep = None;
        }
        if self.heads.iter().any(|head| self.lit(head)) {
            (self.lost, self.relight) = (false, None);
        } else {
            let gone = |name: &String| self.head(name).is_none_or(|head| !head.enabled);
            self.lost |= !were_lit.is_empty() && were_lit.iter().all(gone);
        }

        let newly_lit = |head: &Head| head.enabled && old(&head.name).is_none_or(|old| !old.enabled);
        let lit: Vec<_> = self.heads.iter().filter(|head| newly_lit(head)).map(|head| head.name.as_str()).collect();
        let plugged = self.heads.iter().any(|head| old(&head.name).is_none());
        let kept = self.kept();
        let mut again: Vec<_> = self
            .heads
            .iter()
            .filter(|head| {
                // A screen kept off had to wait for another one to be lit. One that was just turned on by hand
                // stays on, with its kept mode and scale unless Mantle just gave it others.
                plugged
                    || lit.iter().any(|lit| **lit != head.name)
                    || newly_lit(head)
                        && !self.sent.contains_key(&head.name)
                        && self.kept_on(head, &kept).enabled != Some(false)
            })
            .map(|head| head.name.clone())
            .collect();
        if !self.screens.announces_reload() {
            // Only a screen that was as kept, so a refusal is not asked again.
            let reset = self.heads.iter().filter(|head| {
                let kept = self.kept_on(head, &kept);
                let ours = self.asked(head).is_some();
                !ours && !kept.holds(head) && old(&head.name).is_some_and(|old| kept.holds(old))
            });
            for name in reset.map(|head| head.name.clone()).collect::<Vec<_>>() {
                let (rounds, last) = self.rounds.entry(name.clone()).or_insert((0, now));
                *rounds = if now >= *last + GIVE_UP { 1 } else { *rounds + 1 };
                *last = now;
                if *rounds <= ROUNDS {
                    again.push(name);
                    continue;
                }
                self.due.remove(&name);
                if *rounds == ROUNDS + 1 {
                    self.fail(format!("another program keeps changing {name}; what is kept for it is not put back"));
                }
            }
        }
        self.due.extend(again.into_iter().map(|name| (name, now + SETTLE)));
    }

    fn fail(&mut self, error: String) {
        warn!("{error}");
        self.error = Some(error);
    }

    /// Brings the screens and the journal to what they should be.
    fn step(&mut self, now: Instant) {
        self.check_pending(now);
        self.settle(now);
        self.light_a_blanked_one(now);
        let mut batch = self.plan(now);
        for (name, _) in batch.iter().filter(|(_, change)| change.enabled == Some(false)) {
            let Some(head) = self.heads.iter().find(|head| head.name == *name) else { continue };
            let ticket = self.ticket + 1;
            if let Some(dark) = self.dark.iter_mut().find(|dark| dark.debt.monitor.is(head)) {
                (dark.ticket, dark.settled) = (ticket, false);
                continue;
            }
            let back = Change { enabled: Some(true), mode: head.mode, scale: Some(head.scale) };
            let debt = Debt { monitor: Monitor::of(head, &self.heads), back, asked: off() };
            self.dark.push(Dark { debt, ticket, settled: false });
        }
        if let Err(err) = self.write_journal() {
            warn_first!(format!("outputs-{err}"), "no screen is turned off without a way back: {err}");
            batch.retain(|(_, change)| change.enabled != Some(false));
        }
        if batch.is_empty() {
            return;
        }
        self.ticket += 1;
        for (name, change) in &batch {
            debug!("setting {name}: {}", describe(change));
            let head = self.heads.iter().find(|head| head.name == *name).expect("planned from the heads");
            for undo in self.undo.iter_mut().filter(|undo| undo.debt.monitor.is(head)) {
                undo.ticket = undo.ticket.or(Some(self.ticket));
            }
            let same = self.sent.get(name).filter(|sent| sent.change == *change && !sent.shown);
            let tries = same.map_or(0, |sent| sent.tries) + 1;
            let sent = Sent {
                change: *change,
                ticket: self.ticket,
                at: now,
                tries,
                next: now + SETTLE * tries,
                answered: None,
                outcome: None,
                shown: false,
            };
            self.sent.insert(name.clone(), sent);
        }
        self.reread(now);
        self.screens.apply(self.ticket, &self.heads, &batch);
    }

    fn light_a_blanked_one(&mut self, now: Instant) {
        if !self.stranded() || self.relight.is_some_and(|(_, next)| now < next) {
            return;
        }
        let blank = self.enabled();
        let tries = self.relight.map_or(0, |(tries, _)| tries);
        let Some(name) = blank.get(tries as usize % blank.len().max(1)) else {
            self.relight = None;
            return;
        };
        info!("lighting {name}: the last lit screen is gone");
        self.relight = Some((tries + 1, now + SETTLE * (tries + 1)));
        self.screens.power(name, true);
        self.reread(now);
    }

    fn write_journal(&mut self) -> std::io::Result<()> {
        let asked = self.pending.iter().flat_map(|pending| &pending.asked);
        let asked = asked.map(|asked| Debt { monitor: asked.monitor.clone(), back: asked.before, asked: asked.want });
        let undo = self.undo.iter().map(|undo| undo.debt.clone()).chain(asked).collect();
        self.journal.write(Ledger { undo, dark: self.dark.iter().map(|dark| dark.debt.clone()).collect() })
    }

    /// Drops what has been proven, overtaken or run out.
    fn settle(&mut self, now: Instant) {
        let known = self.known(now);
        for mut undo in std::mem::take(&mut self.undo) {
            let head = undo.debt.monitor.find(&self.heads);
            // Off, as it was before a change that turned it on and never showed.
            let stayed_off = head.is_some_and(|head| !head.enabled) && undo.debt.back.enabled == Some(false);
            let Some(head) = head.filter(|_| stayed_off || self.payable(&undo.debt)) else {
                (undo.ticket, undo.since) = (None, now);
                undo.unseen &= head.is_some();
                self.undo.push(undo);
                continue;
            };
            let sent = self.sent.get(&head.name);
            // It moved to another connector at once, and what was sent went to the old one.
            undo.ticket = undo.ticket.filter(|first| sent.is_some_and(|sent| sent.ticket >= *first));
            let answer =
                sent.filter(|sent| sent.proven(known) && undo.ticket.is_some_and(|first| sent.ticket >= first));
            let quiet = undo.ticket.is_none()
                && if stayed_off { sent.is_none_or(|sent| sent.proven(known)) } else { !undo.unseen };
            // Before the compositor did anything, a third value may be what it made of the change.
            undo.unseen &= answer.is_none_or(|sent| sent.outcome != Some(Outcome::Handled));
            if answer.is_some() || quiet {
                let rest = still_owed(undo.debt.back, undo.debt.asked, head);
                if rest.holds(head) && (!undo.unseen || undo.debt.back.holds(head) || stayed_off) {
                    debug!("{} is back, or was changed by something else", head.name);
                    continue;
                }
                if !undo.unseen {
                    undo.debt.back = rest;
                }
            }
            if now >= undo.since + GIVE_UP {
                let back = describe(&undo.debt.back);
                let error = format!("{} did not change back to {back}, and Mantle stopped trying", head.name);
                self.fail(error);
                continue;
            }
            self.undo.push(undo);
        }

        for dark in &mut self.dark {
            let sent = self.sent.get(dark.debt.monitor.connector()).filter(|sent| sent.ticket >= dark.ticket);
            dark.settled |= sent.is_some_and(|s| s.proven(known) && s.outcome == Some(Outcome::Handled));
        }
        self.dark.retain(|dark| !dark.settled || dark.debt.monitor.find(&self.heads).is_none_or(|head| !head.enabled));

        // A blanked screen shows what a reload did to it only once it lights.
        self.due.retain(|name, until| {
            let Some(head) = self.heads.iter().find(|head| head.name == *name) else { return false };
            if head.power == Some(false) {
                *until = now + SETTLE;
            }
            now < *until || self.sent.get(name).is_some_and(|sent| sent.answered.is_none() && now < sent.at + GIVE_UP)
        });
    }

    /// What to send now: for each screen what it should be, unless it is that way or was asked lately.
    fn plan(&mut self, now: Instant) -> Vec<(String, Change)> {
        let (kept, known, stranded) = (self.kept(), self.known(now), self.stranded());
        let mut batch = Vec::new();
        let mut quiet = Vec::new();
        for head in &self.heads {
            let sent = self.sent.get(&head.name);
            let undo = self.undo.iter().find(|undo| undo.debt.monitor.is(head));
            let mut behind = false;
            let mut goal = match undo {
                Some(undo) if self.payable(&undo.debt) => undo.debt.back,
                Some(_) => Change::default(),
                None => {
                    let asked = self.asked(head);
                    let want = asked.map(|asked| asked.want).unwrap_or_default();
                    let unshown = if asked.is_some_and(|asked| asked.seen) { Change::default() } else { want };
                    behind = asked.is_some_and(|asked| asked.behind && !asked.seen);
                    let due = self.due.contains_key(&head.name) && !self.asleep_where_lighting(head);
                    let kept = if due { self.kept_on(head, &kept) } else { Change::default() };
                    unshown.or(kept.without(want))
                }
            };
            if stranded && let Some(dark) = self.dark.iter().find(|dark| dark.debt.monitor.is(head)) {
                let on = Change { enabled: Some(true), ..goal };
                // Its old mode may be why that did not work.
                let failed = |sent: &Sent| {
                    sent.change == on || sent.outcome == Some(Outcome::Refused) || now >= sent.at + SETTLE
                };
                let failed = sent.is_some_and(|sent| sent.change.enabled == Some(true) && failed(sent));
                goal = if failed { on } else { on.or(dark.debt.back) };
            }
            // One that is off is already as an undo or the kept file may want it, and niri would store it.
            if !head.enabled && goal.enabled != Some(true) {
                goal = Change::default();
            }
            let unsent = undo.is_some_and(|undo| undo.ticket.is_none() && self.payable(&undo.debt));
            // Once it holds only the proof is missing, which sending it again would start over.
            let waits = |sent: &Sent| now < sent.next || sent.answered.is_some() && goal.holds(head);
            if goal.is_empty() || goal.holds(head) && undo.is_none() && !behind {
                quiet.push(head.name.clone());
            } else if unsent || !sent.is_some_and(|sent| sent.change == goal && !sent.shown && waits(sent)) {
                batch.push((head.name.clone(), goal));
            }
        }
        for name in quiet {
            if let Some(sent) = self.sent.get_mut(&name) {
                sent.shown = true;
                if sent.proven(known) {
                    self.sent.remove(&name);
                }
            }
        }
        // A screen goes dark only beside one that is lit now and stays lit.
        let goes = |head: &Head| batch.iter().any(|(name, change)| *name == head.name && change.enabled == Some(false));
        if !self.heads.iter().any(|head| self.stays(head) && !goes(head)) {
            batch.retain(|(_, change)| change.enabled != Some(false));
        }
        batch
    }

    fn check_pending(&mut self, now: Instant) {
        let (stranded, known) = (self.stranded(), self.known(now));
        let Some(pending) = &mut self.pending else { return };
        let (mut darkened, mut changed, mut unseen) = (false, false, false);
        for asked in &mut pending.asked {
            // An unplugged screen neither confirms nor contradicts; its undo waits for it. Nothing sent before
            // lands on it any more, so once it is back what it shows counts.
            let Some(head) = asked.monitor.find(&self.heads) else {
                asked.seen = true;
                continue;
            };
            darkened |= asked.want.enabled == Some(false);
            if asked.seen {
                changed |= !asked.want.holds(head);
                continue;
            }
            // The compositor rounds a scale to what it can draw. What it made of this one is what counts.
            if let Some(scale) = asked.want.scale
                && (head.scale - scale).abs() <= ROUNDED
                && asked.before.scale.is_none_or(|old| old != head.scale)
            {
                asked.want.scale = Some(head.scale);
            }
            let proven = self.sent.get(&head.name).is_some_and(|sent| sent.proven(known));
            asked.seen = asked.want.holds(head) && (proven || !asked.behind);
            unseen |= !asked.seen;
        }
        if stranded && darkened {
            self.revert(Some("the last lit screen was unplugged".into()), now);
        } else if changed {
            self.revert(Some("the compositor's config or another program changed the screens".into()), now);
        } else if unseen && now >= pending.settle_by {
            let refused = pending.asked.iter().filter_map(|asked| {
                let head = asked.monitor.find(&self.heads).filter(|head| !asked.want.holds(head))?;
                let (want, got) = (describe(&asked.want), describe(&asked.want.now_on(head)));
                Some(format!("{}: asked for {want}, got {got}", head.name))
            });
            let error = refused.collect::<Vec<_>>().join("; ");
            self.revert(Some(error), now);
        }
        if self.pending.as_ref().is_some_and(|pending| now >= pending.deadline) {
            info!("screen changes were not kept; changing back");
            self.revert(None, now);
        }
    }

    /// Owes every unconfirmed change its undo; [`Self::settle`] drops what no longer shows.
    fn revert(&mut self, error: Option<String>, now: Instant) {
        let Some(pending) = self.pending.take() else { return };
        if let Some(error) = &error {
            warn!("undoing screen changes: {error}");
        }
        self.error = error;
        self.undo.extend(pending.asked.into_iter().map(|asked| owe(asked, now)));
    }

    fn set(&mut self, name: &str, settings: &OutputSettings, now: Instant) -> Result<(), String> {
        let head =
            self.heads.iter().find(|head| head.name == name).ok_or_else(|| format!("no screen is named {name:?}"))?;
        let mut want = Change::resolve(head, settings)?;
        if want.is_empty() {
            return Err("set needs a mode, a scale or enabled".into());
        }
        let first = self.asked(head);
        let on = first.and_then(|asked| asked.want.enabled).unwrap_or(head.enabled);
        if want.enabled == Some(false) {
            if want.mode.is_some() || want.scale.is_some() {
                return Err("enabled = false takes no mode or scale".into());
            }
            if !self.heads.iter().any(|head| head.name != name && self.stays(head)) {
                return Err(format!("{name} is the last lit screen"));
            }
        } else if want.enabled.is_none() && !on {
            return Err(format!("{name} is off; pass enabled = true too"));
        } else if want.enabled == Some(true) && !on {
            let kept = self.kept().get(&head.id(&self.heads)).and_then(|kept| Change::resolve(head, kept).ok());
            want = want.or(kept.unwrap_or_default());
        }
        let full = Change { enabled: Some(true), mode: head.mode, scale: Some(head.scale) };
        let mut before = match want {
            _ if !head.enabled => off(),
            Change { enabled: Some(false), .. } => full,
            // A mode switch may move the scale.
            Change { mode: Some(_), .. } => Change { enabled: None, ..full },
            _ => want.now_on(head),
        };
        let landed = |sent: &Sent| sent.answered.is_some() && sent.change.holds(head) || sent.proven(self.known(now));
        // Settings on their way are what it goes back to, not what it shows until they land: kept ones, and
        // an undo that has not come through. One that did not take is forgotten.
        let sent = self.sent.get(name);
        let undoing = self.undo.iter().find(|undo| undo.debt.monitor.is(head));
        let coming = match undoing
            .filter(|_| sent.is_some_and(|sent| sent.outcome != Some(Outcome::Refused) && !landed(sent)))
        {
            Some(undo) => undo.debt.back,
            None if self.due.contains_key(name) => self.kept_on(head, &self.kept()),
            None => Change::default(),
        };
        if coming.enabled.is_some() || before.enabled != Some(false) {
            before = if coming.enabled == Some(false) { off() } else { coming.or(before) };
        }
        // An earlier "off" that timed out may still land.
        if self.dark.iter().any(|dark| !dark.settled && dark.debt.monitor.is(head)) && before.enabled.is_none() {
            before.enabled = Some(true);
        }
        let monitor = Monitor::of(head, &self.heads);
        let mut behind = sent.is_some_and(|sent| !landed(sent));
        if let Some(first) = first {
            before = first.before.or(before);
            want = if want.enabled == Some(false) { off() } else { want.or(first.want) };
            behind |= !first.seen;
        }
        let asked = Asked { monitor, before, want, behind, seen: false };
        let others = self.pending.iter().flat_map(|pending| &pending.asked).filter(|asked| !asked.monitor.is(head));
        let mut asked: Vec<_> = others.cloned().chain([asked]).collect();
        asked.sort_by(|a, b| a.monitor.connector().cmp(b.monitor.connector()));
        let (overtaken, undo) =
            std::mem::take(&mut self.undo).into_iter().partition(|undo: &Undo| undo.debt.monitor.is(head));
        self.undo = undo;
        let earlier = self.pending.replace(Pending { asked, settle_by: now + SETTLE, deadline: now + COUNTDOWN });
        if let Err(err) = self.write_journal() {
            self.pending = earlier;
            self.undo.extend::<Vec<_>>(overtaken);
            return Err(format!("cannot note how to change back: {err}"));
        }
        Ok(())
    }

    fn keep(&mut self, now: Instant) -> Result<(), String> {
        let Some(pending) = &self.pending else { return Ok(()) };
        let here: Vec<_> =
            pending.asked.iter().filter_map(|asked| Some((asked, asked.monitor.find(&self.heads)?))).collect();
        if here.is_empty() {
            let names: Vec<_> = pending.asked.iter().map(|asked| asked.monitor.connector()).collect();
            return Err(format!("{} was unplugged", names.join(", ")));
        }
        // What is on screen is not final either while kept settings are on their way.
        let moving = |head: &Head| self.sent.get(&head.name).is_some_and(|sent| !sent.shown);
        if here.iter().any(|(asked, head)| !asked.seen || moving(head)) {
            return Err("the screens have not changed yet; try again".into());
        }
        let path = self
            .path
            .clone()
            .or_else(shared::default_outputs_file)
            .ok_or("no outputs_file, and neither $HOME nor $XDG_STATE_HOME")?;
        kept::update(&path, |kept| {
            for (asked, head) in here {
                let id = head.id(&self.heads);
                let earlier = kept.remove(&id).unwrap_or_default();
                let settings = if asked.want.enabled == Some(false) {
                    OutputSettings { enabled: Some(false), ..earlier }
                } else {
                    // What is on screen, not what was asked or kept before: that is what the user confirms.
                    let earlier =
                        Change { mode: earlier.mode.and(head.mode), scale: earlier.scale, enabled: earlier.enabled };
                    let mut now = asked.want.or(earlier).now_on(head);
                    // One kept off may be lit only because no other is.
                    now.enabled = asked.want.enabled.or(earlier.enabled);
                    // One the screen does not list came from the compositor's config and is refused later.
                    now.mode = now.mode.filter(|mode| head.modes.is_empty() || head.modes.contains(mode));
                    now.settings()
                };
                kept.insert(id, settings);
            }
            Ok(())
        })?;
        self.path = Some(path);
        // Nobody can have confirmed what an unplugged screen showed.
        let asked = self.pending.take().into_iter().flat_map(|pending| pending.asked);
        let unplugged = asked.filter(|asked| asked.monitor.find(&self.heads).is_none());
        self.undo.extend(unplugged.map(|asked| owe(asked, now)));
        Ok(())
    }

    /// The kept file, read each time so an edit by hand counts from the next use. A broken one holds nothing.
    fn kept(&self) -> Kept {
        let kept = self.path.as_deref().map(kept::load).unwrap_or(Ok(Kept::new()));
        kept.unwrap_or_else(|err| {
            warn_first!(format!("outputs-{err}"), "no kept screen settings are applied: {err}");
            Kept::new()
        })
    }

    /// What `kept` holds for `head`.
    fn kept_on(&self, head: &Head, kept: &Kept) -> Change {
        let Some(settings) = kept.get(&head.id(&self.heads)) else { return Change::default() };
        let change = Change::resolve(head, settings).unwrap_or_else(|err| {
            warn_first!(format!("outputs-{err}"), "kept screen settings not applied: {err}");
            Change::default()
        });
        if change.enabled == Some(false) { off() } else { change }
    }
}

fn owe(Asked { monitor, before, want, seen, .. }: Asked, now: Instant) -> Undo {
    Undo { debt: Debt { monitor, back: before, asked: want }, unseen: !seen, ticket: None, since: now }
}

/// The part of `back` that `head` needs: where it shows neither the old value nor the one asked for,
/// someone else changed it since. An old value stays in, so that [`Change::holds`] tells when all is back.
fn still_owed(back: Change, asked: Change, head: &Head) -> Change {
    if back.enabled == Some(false) || !head.enabled {
        return back;
    }
    let asked_mode = asked.mode.is_some() && asked.mode_holds(head);
    // A mode switch may have moved the scale along.
    // ponytail: so a scale someone else sets while the new mode is unconfirmed goes back with the mode.
    let moved = asked_mode && !back.mode_holds(head);
    let asked_scale = asked.scale.map_or(moved, |scale| (head.scale - scale).abs() <= ROUNDED);
    Change {
        mode: back.mode.filter(|_| asked_mode || head.mode.is_none() || back.mode_holds(head)),
        scale: back.scale.filter(|_| asked_scale || back.scale_holds(head)),
        enabled: back.enabled,
    }
}

fn off() -> Change {
    Change { enabled: Some(false), ..Change::default() }
}

/// `1920x1080@60.000, scale 2.000, off`.
fn describe(change: &Change) -> String {
    let mode = change.mode.map(|mode| mode.to_string());
    let scale = change.scale.map(|scale| format!("scale {scale:.3}"));
    let enabled = change.enabled.map(|on| if on { "on" } else { "off" }.to_string());
    mode.into_iter().chain(scale).chain(enabled).collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests {
    use super::super::model::Mode;
    use super::*;

    /// A compositor that shows a change only when the test says so, and tests keep the clock.
    #[derive(Default)]
    struct Fake {
        /// Every `apply`, one entry each.
        applied: Vec<Vec<(String, Change)>>,
        ticket: u64,
        powered: Vec<(String, bool)>,
        /// niri: one switch for all.
        one_switch: bool,
        silent_reload: bool,
        /// Answers [`Screens::read`], as Hyprland does; `Err` when it could not.
        shown: Option<Result<Vec<Head>, ()>>,
    }

    impl Screens for Fake {
        fn apply(&mut self, ticket: u64, _: &[Head], changes: &[(String, Change)]) {
            self.ticket = ticket;
            self.applied.push(changes.to_vec());
        }
        fn power(&mut self, name: &str, on: bool) {
            self.powered.push((name.into(), on));
        }
        fn power_all(&mut self, on: bool) -> bool {
            if self.one_switch {
                self.powered.push(("all".into(), on));
            }
            self.one_switch
        }
        fn read(&mut self) -> Option<std::io::Result<Vec<Head>>> {
            Some(self.shown.clone()?.map_err(|()| std::io::Error::other("busy")))
        }
        fn announces_reload(&self) -> bool {
            !self.silent_reload
        }
    }

    const LOW: Mode = Mode { width: 1280, height: 720, refresh: 60_000 };
    const HIGH: Mode = Mode { width: 1920, height: 1080, refresh: 60_000 };

    fn head(name: &str) -> Head {
        Head {
            name: name.into(),
            enabled: true,
            modes: vec![HIGH, LOW, HIGH],
            mode: Some(HIGH),
            scale: 1.0,
            power: Some(true),
            ..Head::default()
        }
    }

    fn scale(scale: f64) -> Change {
        Change { scale: Some(scale), ..Change::default() }
    }

    fn enabled(on: bool) -> Change {
        Change { enabled: Some(on), ..Change::default() }
    }

    struct Rig {
        dir: tempfile::TempDir,
        engine: Engine<Fake>,
        now: Instant,
        /// What the compositor shows.
        heads: Vec<Head>,
    }

    impl Rig {
        fn new(names: &[&str]) -> Self {
            Self::with(names, Fake::default(), "")
        }

        fn with(names: &[&str], fake: Fake, kept: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("kept"), kept).unwrap();
            let now = Instant::now();
            let engine = Engine::new(fake, dir.path().join("journal"), "here".into(), now);
            let mut rig = Self { dir, engine, now, heads: names.iter().map(|name| head(name)).collect() };
            rig.show();
            rig.open();
            rig
        }

        fn kept_path(&self) -> PathBuf {
            self.dir.path().join("kept")
        }

        fn open(&mut self) {
            self.engine.handle(Event::File(self.kept_path()), self.now);
        }

        fn answer(&mut self, outcome: Outcome) {
            self.engine.handle(Event::Done(self.engine.screens.ticket, outcome), self.now);
        }

        fn journal(&self) -> bool {
            self.dir.path().join("journal").exists()
        }

        fn kept(&self) -> Kept {
            kept::load(&self.kept_path()).unwrap()
        }

        fn act(&mut self, action: OutputsAction) {
            self.engine.handle(Event::Action(action), self.now);
        }

        fn set(&mut self, name: &str, change: Change) {
            self.act(OutputsAction::Set { name: name.into(), settings: change.settings() });
        }

        /// The compositor reports what it shows.
        fn show(&mut self) {
            self.engine.handle(Event::Heads(self.heads.clone()), self.now);
        }

        /// The compositor does what the engine asked since the last look, and reports it.
        fn obey(&mut self) {
            for (name, change) in std::mem::take(&mut self.engine.screens.applied).into_iter().flatten() {
                let Some(head) = self.heads.iter_mut().find(|head| head.name == name) else { continue };
                head.mode = change.mode.or(head.mode);
                head.scale = change.scale.unwrap_or(head.scale);
                head.enabled = change.enabled.unwrap_or(head.enabled);
            }
            self.answer(Outcome::Handled);
            self.show();
        }

        /// [`Self::obey`], and long enough to believe it.
        fn settle(&mut self) {
            self.obey();
            self.wait(1.0);
        }

        fn wait(&mut self, seconds: f64) {
            self.now += Duration::from_secs_f64(seconds);
            self.engine.tick(self.now);
        }

        fn asked(&mut self) -> Vec<(String, Change)> {
            std::mem::take(&mut self.engine.screens.applied).into_iter().flatten().collect()
        }

        fn state(&self) -> OutputsState {
            self.engine.state(self.now).unwrap()
        }

        fn error(&self) -> String {
            self.state().error.unwrap_or_default()
        }
    }

    fn ask(name: &str, change: Change) -> (String, Change) {
        (name.into(), change)
    }

    #[test]
    fn an_unconfirmed_change_goes_back_after_fifteen_seconds_and_touches_nothing_else() {
        let mut rig = Rig::new(&["A", "B"]);
        rig.set("A", scale(2.0));
        assert!(rig.journal() && rig.engine.wait(rig.now) == Some(TICK));
        assert_eq!(rig.engine.screens.applied, [vec![ask("A", scale(2.0))]]);
        rig.obey();
        rig.wait(0.5);
        assert_eq!(rig.state().pending, Some(OutputsPending { names: vec!["A".into()], seconds_left: 15 }));
        rig.wait(14.4);
        assert_eq!(rig.state().pending.unwrap().seconds_left, 1);
        assert_eq!(rig.state().outputs[0].modes, ["1920x1080@60.000", "1280x720@60.000"], "each once");
        assert!(rig.asked().is_empty());
        rig.wait(0.1);
        assert_eq!(rig.engine.screens.applied, [vec![ask("A", scale(1.0))]], "only the scale, only on A");
        assert_eq!((rig.state().pending, rig.state().error, rig.journal()), (None, None, true));
        rig.obey();
        assert!(rig.journal(), "its events may still be on their way");
        rig.wait(1.0);
        assert!(!rig.journal() && rig.kept().is_empty());
        rig.wait(5.0);
        assert_eq!(rig.engine.wait(rig.now), None, "asleep until the next event");
    }

    #[test]
    fn keep_saves_what_the_compositor_made_of_it_and_a_later_keep_adds_to_it() {
        let mut rig = Rig::new(&["A"]);
        rig.set("A", scale(1.37));
        rig.heads[0].scale = 1.333;
        rig.show();
        rig.answer(Outcome::Handled);
        rig.act(OutputsAction::Keep);
        rig.wait(60.0);
        assert_eq!(rig.kept()["A"], scale(1.333).settings());
        assert!(rig.state().pending.is_none() && !rig.journal());
        rig.asked();
        rig.set("A", Change { mode: Some(LOW), ..Change::default() });
        rig.obey();
        rig.act(OutputsAction::Keep);
        let both = Change { mode: Some(LOW), scale: Some(1.333), enabled: None }.settings();
        assert_eq!(rig.kept()["A"], both);
        assert_eq!(rig.state().outputs[0].saved, Some(both.clone()));
        rig.set("A", scale(1.333));
        rig.act(OutputsAction::Keep);
        assert_eq!(
            (rig.kept()["A"].clone(), rig.error()),
            (both, String::new()),
            "no event follows what is already so"
        );
    }

    #[test]
    fn a_change_the_compositor_never_shows_is_undone_and_reported() {
        let mut rig = Rig::new(&["A"]);
        rig.set("A", Change { mode: Some(LOW), scale: Some(2.0), enabled: None });
        rig.asked();
        rig.act(OutputsAction::Keep);
        assert!(rig.error().contains("not changed yet") && rig.kept().is_empty());
        rig.wait(4.9);
        assert!(rig.asked().is_empty());
        rig.wait(0.1);
        assert_eq!(rig.asked(), [ask("A", Change { mode: Some(HIGH), scale: Some(1.0), enabled: None })]);
        assert_eq!(
            rig.error(),
            "A: asked for 1280x720@60.000, scale 2.000, got 1920x1080@60.000, scale 1.000",
            "a reply of success means nothing"
        );
    }

    #[test]
    fn revert_undoes_at_once_and_joined_changes_go_back_to_the_first_state() {
        let mut rig = Rig::new(&["A", "B"]);
        rig.set("A", scale(2.0));
        rig.obey();
        rig.wait(10.0);
        rig.set("A", Change { mode: Some(LOW), scale: Some(3.0), enabled: None });
        rig.set("B", scale(1.5));
        rig.obey();
        assert_eq!(rig.state().pending, Some(OutputsPending { names: vec!["A".into(), "B".into()], seconds_left: 15 }));
        rig.act(OutputsAction::Revert);
        let back = Change { mode: Some(HIGH), scale: Some(1.0), enabled: None };
        assert_eq!(rig.asked(), [ask("A", back), ask("B", scale(1.0))]);
    }

    #[test]
    fn what_a_screen_cannot_do_is_refused_before_anything_changes() {
        let mut rig = Rig::new(&["A"]);
        let hostile = "A\" }) os.execute(\"id\") --";
        for (name, settings, reason) in [
            (hostile, scale(2.0).settings(), "no screen is named"),
            ("A", OutputSettings { mode: Some("800x600".into()), ..Default::default() }, "has no mode"),
            ("A", OutputSettings { mode: Some("1x1; exec id".into()), ..Default::default() }, "is not a mode"),
            ("A", scale(50.0).settings(), "is not between"),
            ("A", OutputSettings::default(), "needs a mode"),
            ("A", enabled(false).settings(), "last lit screen"),
        ] {
            rig.act(OutputsAction::Set { name: name.into(), settings });
            assert!(rig.error().contains(reason), "{}", rig.error());
        }
        assert!(rig.asked().is_empty() && rig.state().pending.is_none() && !rig.journal());
        rig.set("A", scale(2.0));
        assert_eq!(rig.error(), "", "one that works clears it");
    }

    #[test]
    fn the_last_screen_counts_disables_still_on_their_way() {
        let mut rig = Rig::new(&["A", "B"]);
        rig.set("A", enabled(false));
        rig.set("B", enabled(false));
        assert!(rig.error().contains("B is the last lit screen"));
        assert_eq!(rig.asked(), [ask("A", enabled(false))]);
    }

    #[test]
    fn a_disabled_screen_comes_back_with_its_mode_and_scale() {
        let mut rig = Rig::new(&["A", "B"]);
        for with in [mode(LOW), scale(2.0)] {
            rig.set("A", with.or(enabled(false)));
            assert!(rig.error().contains("no mode or scale") && rig.asked().is_empty());
        }
        rig.set("A", enabled(false));
        assert_eq!(rig.engine.screens.applied, [vec![ask("A", enabled(false))]]);
        rig.obey();
        let entry = rig.state().outputs.remove(0);
        assert_eq!((entry.enabled, entry.mode, entry.scale, entry.power), (false, None, None, None));
        rig.set("A", scale(2.0));
        assert!(rig.error().contains("A is off"));
        rig.wait(15.0);
        assert_eq!(rig.asked(), [ask("A", Change { mode: Some(HIGH), scale: Some(1.0), enabled: Some(true) })]);
    }

    /// Hyprland drops every live rule on a config save, sway on `reload`.
    #[test]
    fn a_reload_that_drops_the_change_ends_the_countdown_and_kept_settings_are_sent_once() {
        let mut rig = Rig::with(&["A", "B"], Fake::default(), r#"{"A":{"scale":1.5},"B":{"scale":1.25}}"#);
        assert_eq!(rig.asked(), [ask("A", scale(1.5)), ask("B", scale(1.25))], "applied by `open`, no UI involved");
        rig.heads[0].scale = 1.5;
        rig.heads[1].scale = 1.25;
        rig.show();
        rig.answer(Outcome::Handled);
        rig.set("A", scale(2.0));
        rig.obey();

        rig.engine.handle(Event::Reloaded, rig.now);
        assert!(rig.asked().is_empty(), "nothing has changed yet");
        (rig.heads[0].scale, rig.heads[1].scale) = (1.0, 1.0);
        rig.show();
        let kept = [ask("A", scale(1.5)), ask("B", scale(1.25))];
        assert_eq!(rig.engine.screens.applied, [kept.to_vec()], "the reload was the undo; what is kept goes on top");
        assert!(rig.error().contains("changed the screens") && rig.state().pending.is_none());

        rig.obey();
        rig.wait(6.0);
        rig.heads[0].scale = 1.0;
        rig.show();
        assert!(rig.asked().is_empty(), "long after a reload, another program's change stays");
        rig.engine.handle(Event::Reloaded, rig.now);
        assert_eq!(rig.asked(), [ask("A", scale(1.5))]);
    }

    /// Hyprland's rule repeats the whole screen, so sending it before the new config shows would undo the
    /// user's edit.
    #[test]
    fn where_screens_are_read_kept_settings_wait_until_the_reload_shows() {
        let mut heads = vec![Head { scale: 2.0, ..head("A") }, head("B")];
        heads[1].scale = 1.5;
        let fake = Fake { shown: Some(Ok(heads.clone())), ..Fake::default() };
        let mut rig = Rig::with(&["A", "B"], fake, r#"{"A":{"scale":2.0},"B":{"scale":1.5}}"#);
        rig.engine.handle(Event::Reloaded, rig.now);
        assert!(rig.asked().is_empty());
        rig.engine.screens.shown = Some(Err(()));
        rig.show();
        rig.wait(0.2);
        assert!(rig.asked().is_empty(), "the protocol's list is no stand-in for a read that failed");
        (heads[0].scale, heads[1].enabled) = (1.0, false);
        rig.engine.screens.shown = Some(Ok(heads));
        rig.wait(0.2);
        assert_eq!(rig.asked(), [ask("A", scale(2.0))], "B is off in the config now");
        for _ in 0..60 {
            rig.answer(Outcome::Refused);
            rig.wait(0.2);
        }
        assert!(rig.asked().len() < 3 && rig.engine.wait(rig.now).is_none(), "a refusal is not asked forever");
    }

    #[test]
    fn a_reload_that_keeps_the_change_keeps_the_countdown() {
        let mut rig = Rig::new(&["A"]);
        rig.set("A", scale(2.0));
        rig.obey();
        rig.engine.handle(Event::Reloaded, rig.now);
        rig.show();
        assert!(rig.state().pending.is_some() && rig.asked().is_empty());
    }

    /// mango resets screens on a reload it announces to nobody.
    #[test]
    fn a_silent_compositor_gets_a_kept_screen_put_back_once_per_change() {
        let fake = Fake { silent_reload: true, ..Fake::default() };
        let mut rig = Rig::with(&["A"], fake, r#"{"A":{"scale":2.0}}"#);
        rig.obey();
        rig.wait(6.0);
        assert!(rig.asked().is_empty());
        rig.heads[0].scale = 1.0;
        rig.show();
        assert_eq!(rig.asked(), [ask("A", scale(2.0))]);
        rig.show();
        assert!(rig.asked().is_empty(), "a refusal is not asked again");
        rig.heads[0].scale = 2.0;
        rig.show();
        (rig.heads[0].scale, rig.heads[0].power) = (1.0, Some(false));
        rig.show();
        assert!(rig.asked().is_empty(), "a blanked screen stays blank");
        rig.wait(60.0);
        rig.heads[0].power = Some(true);
        rig.show();
        assert_eq!(rig.asked(), [ask("A", scale(2.0))]);
    }

    #[test]
    fn a_plugged_in_screen_gets_what_is_kept_for_it_and_an_unplugged_ones_undo_waits() {
        let mut rig = Rig::with(&["A"], Fake::default(), r#"{"B":{"scale":2.0}}"#);
        assert!(rig.asked().is_empty());
        rig.heads.push(head("B"));
        rig.show();
        assert_eq!(rig.engine.screens.applied, [vec![ask("B", scale(2.0))]]);
        rig.obey();

        rig.set("B", Change { mode: Some(LOW), ..Change::default() });
        rig.obey();
        let unplugged = rig.heads.pop().unwrap();
        rig.show();
        rig.wait(15.0);
        assert!(rig.asked().is_empty() && rig.state().pending.is_none());
        assert!(rig.journal(), "the undo is still owed");
        rig.heads.push(unplugged);
        rig.show();
        assert_eq!(rig.engine.screens.applied, [vec![ask("B", scale(2.0).or(mode(HIGH)))]]);
        rig.settle();
        assert!(!rig.journal());
    }

    #[test]
    fn unplugging_the_other_screen_lights_the_one_kept_off_until_it_returns() {
        let mut rig = Rig::with(&["A", "B"], Fake::default(), r#"{"A":{"enabled":false}}"#);
        rig.obey();
        assert!(!rig.heads[0].enabled);
        let other = rig.heads.pop().unwrap();
        rig.show();
        let lit = Change { mode: Some(HIGH), scale: Some(1.0), enabled: Some(true) };
        assert_eq!(rig.engine.screens.applied, [vec![ask("A", lit)]]);
        rig.show();
        assert_eq!(rig.engine.screens.applied.len(), 1, "once");
        rig.obey();
        rig.heads.push(other);
        rig.show();
        assert_eq!(rig.asked(), [ask("A", enabled(false))]);
        assert_eq!(rig.kept()["A"], enabled(false).settings(), "the file is untouched");
    }

    #[test]
    fn unplugging_the_other_screen_ends_a_countdown_that_turned_this_one_off() {
        let mut rig = Rig::new(&["A", "B"]);
        rig.set("A", enabled(false));
        rig.obey();
        rig.heads.pop();
        rig.show();
        assert_eq!(rig.asked(), [ask("A", Change { mode: Some(HIGH), scale: Some(1.0), enabled: Some(true) })]);
    }

    #[test]
    fn kept_settings_never_turn_every_screen_off() {
        let mut rig = Rig::new(&["A", "B"]);
        rig.heads[1].enabled = false;
        rig.show();
        std::fs::write(rig.kept_path(), r#"{"A":{"enabled":false}}"#).unwrap();
        rig.engine.handle(Event::Reloaded, rig.now);
        assert!(rig.asked().is_empty());
        std::fs::write(rig.kept_path(), r#"{"A":{"enabled":false},"B":{"enabled":true}}"#).unwrap();
        rig.engine.handle(Event::Reloaded, rig.now);
        assert_eq!(rig.engine.screens.applied, [vec![ask("B", enabled(true))]], "one is lit first");
        rig.obey();
        assert_eq!(rig.asked(), [ask("A", enabled(false))]);
    }

    #[test]
    fn a_screen_the_config_turned_off_stays_off_unless_kept_on() {
        let kept = r#"{"A":{"scale":2.0},"B":{"enabled":true,"scale":2.0}}"#;
        let mut rig = Rig::with(&["A", "B", "C"], Fake::default(), "");
        rig.heads[0].enabled = false;
        rig.heads[1].enabled = false;
        rig.show();
        std::fs::write(rig.kept_path(), kept).unwrap();
        rig.engine.handle(Event::Reloaded, rig.now);
        assert_eq!(rig.asked(), [ask("B", Change { scale: Some(2.0), enabled: Some(true), mode: None })]);
        rig.set("A", Change { scale: Some(2.0), ..enabled(true) });
        rig.settle();
        rig.act(OutputsAction::Revert);
        assert_eq!(rig.asked(), [ask("A", enabled(false))]);
    }

    /// The next Mantle on this compositor instance undoes what a killed one left, before any UI.
    #[test]
    fn a_dead_supervisors_change_is_undone_by_the_next() {
        let mut rig = Rig::new(&["A"]);
        rig.set("A", scale(2.0));
        rig.obey();
        let mut rig = restarted(rig);
        rig.show();
        assert_eq!(rig.engine.screens.applied, [vec![ask("A", scale(1.0))]]);
        rig.settle();
        assert!(!rig.journal() && rig.state().pending.is_none());
    }

    #[test]
    fn a_broken_kept_file_applies_nothing_and_keep_does_not_overwrite_it() {
        let broken = r#"{"A":{"scale":2.0},"B":{"scale":"big"}}"#;
        let mut rig = Rig::with(&["A", "B"], Fake::default(), broken);
        assert!(rig.asked().is_empty());
        rig.set("A", scale(1.5));
        rig.obey();
        rig.act(OutputsAction::Keep);
        assert!(rig.error().contains("invalid type"), "{}", rig.error());
        assert!(rig.state().pending.is_some(), "still counting down");
        assert_eq!(std::fs::read_to_string(rig.kept_path()).unwrap(), broken);
    }

    #[test]
    fn a_configuration_refused_for_moving_screens_is_sent_again() {
        let mut rig = Rig::with(&["A", "B"], Fake::default(), r#"{"B":{"scale":1.5}}"#);
        rig.asked();
        rig.set("A", scale(2.0));
        rig.asked();
        rig.answer(Outcome::Stale);
        assert_eq!(rig.asked(), [ask("A", scale(2.0))]);
        rig.heads[0].scale = 2.0;
        rig.show();
        rig.act(OutputsAction::Revert);
        rig.asked();
        rig.answer(Outcome::Stale);
        assert_eq!(rig.asked(), [ask("A", scale(1.0))], "an undo too");
    }

    #[test]
    fn power_reaches_only_a_screen_that_reports_it_and_starts_no_countdown() {
        let mut rig = Rig::new(&["A", "B", "C"]);
        rig.heads[1].power = None;
        rig.heads[2].enabled = false;
        rig.show();
        for name in ["A", "B", "C", "nope"] {
            rig.act(OutputsAction::Power { name: name.into(), on: false });
        }
        assert_eq!(rig.engine.screens.powered, [("A".to_string(), false)]);
        rig.heads[1].power = Some(true);
        rig.show();
        rig.engine.screens.powered.clear();
        rig.act(OutputsAction::PowerAll { on: false });
        assert_eq!(rig.engine.screens.powered, [("A".to_string(), false), ("B".to_string(), false)]);
        rig.engine.screens.one_switch = true;
        rig.act(OutputsAction::PowerAll { on: true });
        assert_eq!(rig.engine.screens.powered.last(), Some(&("all".to_string(), true)));
        assert!(rig.state().pending.is_none() && !rig.journal());
    }

    fn named(name: &str, serial: &str) -> Head {
        Head { make: "Dell".into(), model: "U27".into(), serial: serial.into(), ..head(name) }
    }

    fn mode(mode: Mode) -> Change {
        Change { mode: Some(mode), ..Change::default() }
    }

    /// The next Supervisor on this compositor.
    fn restarted(rig: Rig) -> Rig {
        let Rig { dir, engine, now, heads } = rig;
        drop(engine);
        let engine = Engine::new(Fake::default(), dir.path().join("journal"), "here".into(), now);
        Rig { dir, engine, now, heads }
    }

    #[test]
    fn an_old_mode_the_screen_does_not_list_is_still_undone() {
        let custom = Mode { width: 2560, height: 1440, refresh: 75_000 };
        let mut rig = Rig::new(&["A"]);
        rig.heads[0] = Head { mode: Some(custom), ..named("A", "S1") };
        rig.show();
        rig.set("A", mode(LOW));
        rig.obey();
        rig.act(OutputsAction::Revert);
        assert_eq!(rig.asked().last().map(|(_, change)| change.mode), Some(Some(custom)));
    }

    #[test]
    fn an_undo_sent_before_the_change_shows_is_still_owed() {
        let mut rig = Rig::new(&["A"]);
        rig.set("A", scale(2.0));
        rig.act(OutputsAction::Revert);
        rig.asked();
        rig.show();
        assert!(rig.journal(), "the old state on screen proves nothing yet");
        rig.heads[0].scale = 2.0;
        rig.show();
        rig.answer(Outcome::Stale);
        rig.wait(1.0);
        assert_eq!(rig.asked().last(), Some(&ask("A", scale(1.0))));
        rig.heads[0].scale = 1.0;
        rig.settle();
        assert!(!rig.journal());
    }

    #[test]
    fn a_virtual_screen_may_come_back_with_a_refresh_it_did_not_have() {
        let mut rig = Rig::new(&["A"]);
        rig.heads[0].mode = Some(Mode { refresh: 0, ..LOW });
        rig.show();
        rig.set("A", mode(HIGH));
        rig.settle();
        rig.act(OutputsAction::Revert);
        rig.obey();
        rig.heads[0].mode = Some(LOW);
        rig.show();
        rig.wait(1.0);
        assert!(!rig.journal());
    }

    #[test]
    fn an_undo_that_shows_late_is_not_sent_twice() {
        let mut rig = Rig::new(&["A"]);
        rig.set("A", scale(2.0));
        rig.asked();
        rig.act(OutputsAction::Revert);
        assert_eq!(rig.asked(), [ask("A", scale(1.0))]);
        rig.wait(0.5);
        rig.heads[0].scale = 2.0;
        rig.show();
        rig.answer(Outcome::Handled);
        rig.heads[0].scale = 1.0;
        rig.show();
        rig.wait(0.6);
        assert!(rig.asked().is_empty() && rig.journal());
        rig.wait(0.4);
        assert!(!rig.journal());
    }

    #[test]
    fn a_refused_rescue_is_tried_again() {
        for outcome in [Outcome::Refused, Outcome::Stale] {
            let mut rig = Rig::with(&["A", "B"], Fake::default(), r#"{"A":{"enabled":false}}"#);
            rig.obey();
            rig.heads.pop();
            rig.show();
            rig.asked();
            rig.answer(outcome);
            rig.wait(5.0);
            assert_eq!(rig.asked().last().and_then(|(_, change)| change.enabled), Some(true), "{outcome:?}");
        }
    }

    #[test]
    fn the_rescue_needs_neither_the_kept_file_nor_the_same_id() {
        for case in ["twins", "broken file", "other file"] {
            let mut rig = Rig::new(&["A", "B"]);
            rig.heads = vec![named("A", "S1"), named("B", if case == "twins" { "S1" } else { "S2" })];
            rig.show();
            rig.set("A", enabled(false));
            rig.obey();
            rig.act(OutputsAction::Keep);
            match case {
                "broken file" => std::fs::write(rig.kept_path(), "{").unwrap(),
                "other file" => rig.engine.handle(Event::File("/nonexistent".into()), rig.now),
                _ => {}
            }
            rig.heads.pop();
            rig.show();
            assert!(rig.asked().iter().any(|(_, change)| change.enabled == Some(true)), "{case}");
        }
    }

    #[test]
    fn a_screen_kept_off_is_lit_at_start_when_it_is_the_only_one() {
        let mut rig = Rig::with(&["A", "B"], Fake::default(), r#"{"A":{"enabled":false}}"#);
        rig.obey();
        rig.heads.pop();
        let mut rig = restarted(rig);
        rig.show();
        assert!(rig.asked().iter().any(|(_, change)| change.enabled == Some(true)));
    }

    #[test]
    fn keep_forgets_its_own_undo_while_another_screens_is_owed() {
        let mut rig = Rig::new(&["A", "B"]);
        rig.set("B", scale(2.0));
        rig.obey();
        rig.heads.pop();
        rig.show();
        rig.act(OutputsAction::Revert);
        rig.set("A", scale(1.5));
        rig.obey();
        rig.act(OutputsAction::Keep);
        let mut rig = restarted(rig);
        rig.show();
        assert!(!rig.asked().iter().any(|(name, _)| name == "A"), "A was kept");
    }

    #[test]
    fn an_undo_follows_the_monitor_not_the_connector() {
        let mut rig = Rig::new(&["A", "B"]);
        rig.heads[1] = named("B", "S1");
        rig.show();
        rig.set("B", scale(2.0));
        rig.obey();
        rig.heads.pop();
        rig.show();
        rig.act(OutputsAction::Revert);
        rig.heads.push(Head { scale: 3.0, ..named("B", "S2") });
        rig.show();
        assert!(rig.asked().is_empty(), "another monitor on the same connector");
    }

    #[test]
    fn what_the_user_saved_in_the_config_is_not_overwritten_by_the_undo() {
        let mut rig = Rig::new(&["A"]);
        rig.set("A", scale(2.0));
        rig.obey();
        rig.engine.handle(Event::Reloaded, rig.now);
        rig.heads[0].scale = 1.25;
        rig.show();
        assert!(rig.asked().is_empty() && rig.state().pending.is_none());
    }

    #[test]
    fn a_reload_while_blanked_is_made_good_when_the_screen_lights() {
        let mut rig = Rig::with(&["A"], Fake::default(), r#"{"A":{"scale":2.0}}"#);
        rig.obey();
        rig.heads[0].power = Some(false);
        rig.show();
        rig.engine.handle(Event::Reloaded, rig.now);
        (0..100).for_each(|_| rig.wait(0.2));
        rig.heads[0].power = Some(true);
        rig.show();
        rig.heads[0].scale = 1.0;
        rig.show();
        assert_eq!(rig.asked(), [ask("A", scale(2.0))]);
    }

    #[test]
    fn a_kept_off_screen_comes_on_with_its_kept_mode_and_scale() {
        let kept = r#"{"A":{"enabled":false,"mode":"1280x720@60","scale":2.0}}"#;
        let mut rig = Rig::with(&["A", "B"], Fake::default(), kept);
        rig.obey();
        rig.set("A", enabled(true));
        assert_eq!(rig.asked(), [ask("A", Change { mode: Some(LOW), scale: Some(2.0), enabled: Some(true) })]);
    }

    #[test]
    fn nearby_refresh_rates_and_scales_are_different_settings() {
        let slow = Mode { refresh: 59_940, ..HIGH };
        for want in [mode(slow), scale(1.04)] {
            let mut rig = Rig::new(&["A"]);
            rig.heads[0].modes.push(slow);
            rig.show();
            rig.set("A", want);
            rig.show();
            rig.act(OutputsAction::Keep);
            assert!(rig.kept().is_empty(), "nothing changed yet: {want:?}");
        }
    }

    #[test]
    fn the_scale_a_mode_switch_moved_goes_back_too() {
        let mut rig = Rig::new(&["A"]);
        rig.set("A", mode(LOW));
        rig.asked();
        (rig.heads[0].mode, rig.heads[0].scale) = (Some(LOW), 1.25);
        rig.show();
        rig.act(OutputsAction::Revert);
        assert_eq!(rig.asked(), [ask("A", Change { scale: Some(1.0), ..mode(HIGH) })]);
    }

    #[test]
    fn a_reload_may_take_seconds_to_reset_a_screen() {
        let mut rig = Rig::with(&["A"], Fake::default(), r#"{"A":{"scale":2.0}}"#);
        rig.obey();
        rig.engine.handle(Event::Reloaded, rig.now);
        rig.wait(3.0);
        rig.heads[0].scale = 1.0;
        rig.show();
        assert_eq!(rig.asked(), [ask("A", scale(2.0))]);
    }

    /// A change back is not done because the screen still shows the first state.
    #[test]
    fn a_quick_change_of_mind_waits_for_the_change_before_it() {
        let mut rig = Rig::new(&["A"]);
        rig.set("A", scale(2.0));
        rig.set("A", scale(1.0));
        assert_eq!(rig.asked(), [ask("A", scale(2.0)), ask("A", scale(1.0))]);
        assert!(rig.state().pending.is_some());
        rig.act(OutputsAction::Keep);
        assert!(rig.error().contains("not changed yet"));
        rig.heads[0].scale = 2.0;
        rig.show();
        rig.heads[0].scale = 1.0;
        rig.obey();
        rig.wait(1.0);
        rig.act(OutputsAction::Keep);
        assert_eq!((rig.error(), rig.kept()["A"].clone()), (String::new(), scale(1.0).settings()));
    }

    /// A at scale 2 as kept, after a config reload that is about to reset it to 1.
    fn reloaded_after_keep() -> Rig {
        let mut rig = Rig::new(&["A", "B"]);
        rig.set("A", scale(2.0));
        rig.settle();
        rig.act(OutputsAction::Keep);
        rig.engine.handle(Event::Reloaded, rig.now);
        rig
    }

    #[test]
    fn a_change_made_while_kept_settings_are_on_their_way_goes_back_to_those() {
        let mut rig = reloaded_after_keep();
        rig.heads[0].scale = 1.0;
        rig.show();
        assert_eq!(rig.asked(), [ask("A", scale(2.0))]);
        rig.wait(6.0);
        rig.set("A", scale(1.25));
        rig.obey();
        rig.act(OutputsAction::Revert);
        assert_eq!(rig.asked(), [ask("A", scale(2.0))]);
    }

    #[test]
    fn keep_waits_for_kept_settings_on_their_way() {
        let mut rig = reloaded_after_keep();
        rig.set("A", enabled(true));
        rig.heads[0].scale = 1.0;
        rig.show();
        rig.act(OutputsAction::Keep);
        assert!(rig.error().contains("not changed yet") && rig.kept()["A"] == scale(2.0).settings());
    }

    /// The undo lands first, so that is what the new change is made to.
    #[test]
    fn a_change_made_while_an_undo_is_on_its_way_goes_back_to_what_that_gives() {
        let mut rig = Rig::new(&["A"]);
        rig.set("A", mode(LOW));
        rig.settle();
        rig.act(OutputsAction::Revert);
        rig.asked();
        rig.set("A", scale(2.0));
        assert_eq!(rig.asked(), [ask("A", scale(2.0))]);
        (rig.heads[0].mode, rig.heads[0].scale) = (Some(HIGH), 2.0);
        rig.show();
        rig.act(OutputsAction::Keep);
        assert!(rig.error().contains("not changed yet"), "until it is answered");
        rig.answer(Outcome::Handled);
        rig.wait(1.0);
        rig.act(OutputsAction::Keep);
        assert_eq!((rig.kept()["A"].clone(), rig.journal()), (scale(2.0).settings(), false));
    }

    #[test]
    fn a_mode_only_the_config_knows_is_not_kept() {
        let mut rig = Rig::with(&["A"], Fake::default(), r#"{"A":{"mode":"1280x720@60"}}"#);
        rig.obey();
        rig.wait(6.0);
        rig.heads[0].mode = Some(Mode { width: 1000, height: 700, refresh: 60_000 });
        rig.show();
        rig.set("A", scale(2.0));
        rig.settle();
        rig.act(OutputsAction::Keep);
        assert_eq!(rig.kept()["A"], scale(2.0).settings());
    }

    #[test]
    fn a_screen_that_is_off_owes_its_mode_until_it_lights() {
        let mut rig = Rig::new(&["A", "B"]);
        rig.set("A", mode(LOW));
        rig.settle();
        rig.heads[0].enabled = false;
        rig.engine.revert(None, rig.now);
        rig.show();
        rig.asked();
        rig.wait(6.0);
        assert!(rig.engine.undone() && rig.journal() && rig.error().is_empty() && rig.asked().is_empty());
        rig.heads[0].enabled = true;
        rig.show();
        assert_eq!(rig.asked(), [ask("A", Change { scale: Some(1.0), ..mode(HIGH) })]);
    }

    #[test]
    fn the_engine_wakes_only_while_something_may_come() {
        let mut rig = Rig::new(&["A", "B"]);
        rig.wait(6.0);
        assert_eq!(rig.engine.wait(rig.now), None);
        rig.engine.handle(Event::Stale, rig.now);
        assert_eq!(rig.engine.wait(rig.now), Some(TICK), "the screens are read again");
        rig.wait(6.0);
        rig.heads.push(head("C"));
        rig.show();
        assert_eq!(rig.engine.wait(rig.now), Some(TICK), "a new screen may be reset yet");
        rig.wait(6.0);
        rig.set("A", scale(2.0));
        rig.settle();
        rig.wait(6.0);
        assert!(rig.engine.wait(rig.now) == Some(TICK) && !rig.engine.undone(), "the countdown");
        rig.act(OutputsAction::Revert);
        assert!(!rig.engine.undone());
        rig.wait(6.0);
        rig.engine.reread_until = None;
        rig.engine.due.clear();
        assert_eq!(rig.engine.wait(rig.now), Some(SETTLE * 2), "the undo's third try");
        rig.settle();
        rig.heads.iter_mut().for_each(|head| head.power = Some(false));
        rig.show();
        rig.engine.handle(Event::Reloaded, rig.now);
        rig.wait(6.0);
        assert_eq!(rig.engine.wait(rig.now), None, "a blanked screen lighting is an event");
        rig.heads.iter_mut().for_each(|head| head.enabled = false);
        rig.show();
        rig.wait(6.0);
        assert_eq!(rig.engine.wait(rig.now), None, "the config turned them off");
    }

    #[test]
    fn a_change_cancelled_by_moving_screens_goes_again_at_once_then_ever_later() {
        let mut rig = Rig::new(&["A"]);
        rig.set("A", scale(2.0));
        rig.answer(Outcome::Stale);
        assert_eq!(rig.asked().len(), 2);
        rig.answer(Outcome::Stale);
        assert!(rig.asked().is_empty());
        rig.wait(0.2);
        assert_eq!(rig.asked().len(), 1);
    }

    #[test]
    fn a_screen_kept_off_goes_off_again_beside_another_but_not_when_lit_by_hand() {
        let mut rig = Rig::with(&["A", "B"], Fake::default(), r#"{"A":{"enabled":false}}"#);
        rig.settle();
        rig.wait(6.0);
        assert_eq!(rig.engine.wait(rig.now), None);
        rig.heads[0].enabled = true;
        rig.show();
        assert!(rig.asked().is_empty(), "lit by hand");
        rig.heads[1].enabled = false;
        rig.show();
        rig.wait(6.0);
        rig.heads[1].enabled = true;
        rig.show();
        assert_eq!(rig.asked(), [ask("A", enabled(false))]);
    }

    #[test]
    fn a_silent_compositor_that_refused_a_kept_setting_is_not_asked_when_another_screen_changes() {
        let fake = Fake { silent_reload: true, ..Fake::default() };
        let mut rig = Rig::with(&["A", "B"], fake, r#"{"A":{"scale":2.0}}"#);
        rig.heads[1].scale = 2.0;
        rig.show();
        rig.answer(Outcome::Refused);
        rig.wait(6.0);
        rig.asked();
        rig.heads[1].scale = 1.0;
        rig.show();
        assert!(rig.asked().is_empty());
    }

    #[test]
    fn no_screen_goes_dark_when_the_way_back_cannot_be_noted() {
        let mut rig = Rig::new(&["A", "B"]);
        rig.engine.journal = Journal::recover("/nonexistent/journal".into(), String::new()).0;
        std::fs::write(rig.kept_path(), r#"{"A":{"enabled":false},"B":{"scale":2.0}}"#).unwrap();
        rig.engine.handle(Event::Reloaded, rig.now);
        assert_eq!(rig.asked(), [ask("B", scale(2.0))]);
    }

    #[test]
    fn an_undo_is_sent_once_while_the_compositor_works_on_it() {
        let mut rig = Rig::new(&["A", "B"]);
        rig.set("A", scale(2.0));
        rig.settle();
        rig.act(OutputsAction::Revert);
        assert_eq!(rig.asked().len(), 1);
        rig.wait(0.2);
        assert!(rig.asked().is_empty());
        rig.answer(Outcome::Handled);
        rig.wait(4.8);
        assert_eq!(rig.asked().len(), 1, "it did nothing");
    }

    impl Rig {
        fn power(&mut self, name: &str, on: bool) {
            self.act(OutputsAction::Power { name: name.into(), on });
        }

        /// The screens go dark or light up, and the compositor says so.
        fn blank(&mut self, names: &[&str], on: bool) {
            for head in self.heads.iter_mut().filter(|head| names.contains(&&*head.name)) {
                head.power = Some(on);
            }
            self.show();
        }

        fn powered(&mut self) -> Vec<(String, bool)> {
            std::mem::take(&mut self.engine.screens.powered)
        }

        /// Ticks as the thread does.
        fn run(&mut self, seconds: u32) {
            (0..seconds * 5).for_each(|_| self.wait(0.2));
        }

        /// The compositor answers whatever it was sent, one answer each second.
        fn refuse(&mut self, seconds: u32) -> usize {
            let mut sent = 0;
            for _ in 0..seconds {
                sent += self.asked().len();
                self.answer(Outcome::Refused);
                self.run(1);
            }
            sent + self.asked().len()
        }
    }

    #[test]
    fn a_blanked_screen_lights_when_the_last_lit_one_is_unplugged() {
        for reported_first in [true, false] {
            let mut rig = Rig::new(&["A", "B"]);
            rig.power("A", false);
            if reported_first {
                rig.blank(&["A"], false);
            }
            rig.heads.pop();
            rig.show();
            rig.blank(&["A"], false);
            assert_eq!(rig.powered(), [("A".into(), false), ("A".into(), true)], "{reported_first}");
            assert!(rig.engine.wait(rig.now).is_some());
            rig.run(6);
            assert_eq!(rig.powered(), [("A".into(), true)], "again while it stays dark");
            rig.blank(&["A"], true);
            rig.run(6);
            assert!(rig.powered().is_empty() && rig.engine.wait(rig.now).is_none());
        }
    }

    #[test]
    fn no_screen_is_turned_off_beside_a_blanked_one() {
        let mut rig = Rig::with(&["A", "B"], Fake::default(), "");
        rig.power("A", false);
        rig.set("B", enabled(false));
        assert!(rig.error().contains("last lit screen"), "{}", rig.error());
        rig.blank(&["A"], false);
        rig.set("B", enabled(false));
        assert!(rig.error().contains("last lit screen") && rig.asked().is_empty());
        std::fs::write(rig.kept_path(), r#"{"B":{"enabled":false}}"#).unwrap();
        rig.engine.handle(Event::Reloaded, rig.now);
        rig.run(1);
        assert!(rig.asked().is_empty(), "nor by the kept file");
    }

    #[test]
    fn a_blanked_screen_plugged_back_in_counts_as_lit() {
        let mut rig = Rig::new(&["A", "B"]);
        rig.power("B", false);
        rig.blank(&["B"], false);
        rig.heads.pop();
        rig.show();
        rig.heads.push(head("B"));
        rig.show();
        rig.set("A", enabled(false));
        assert_eq!((rig.error(), rig.asked()), (String::new(), vec![ask("A", enabled(false))]));
    }

    #[test]
    fn power_ends_the_dark_also_on_a_screen_kept_off() {
        let mut rig = Rig::with(&["A", "B"], Fake::default(), r#"{"A":{"enabled":false}}"#);
        rig.settle();
        rig.power("B", false);
        rig.blank(&["B"], false);
        rig.heads.pop();
        rig.show();
        assert!(rig.asked().is_empty(), "the dark was asked for");
        rig.power("A", true);
        assert_eq!(rig.asked().last().and_then(|(_, change)| change.enabled), Some(true));
    }

    #[test]
    fn screens_blanked_on_purpose_stay_dark_when_one_is_unplugged() {
        let mut rig = Rig::with(&["A", "B", "C"], Fake::default(), r#"{"A":{"enabled":false}}"#);
        rig.settle();
        rig.act(OutputsAction::PowerAll { on: false });
        rig.powered();
        rig.blank(&["B", "C"], false);
        rig.heads.pop();
        rig.show();
        rig.heads.pop();
        rig.show();
        rig.run(10);
        assert!(rig.powered().is_empty() && rig.asked().is_empty());
        rig.act(OutputsAction::PowerAll { on: true });
        assert_eq!(rig.asked().last().and_then(|(_, change)| change.enabled), Some(true), "the only one left is off");

        let mut rig = Rig::new(&["A", "B"]);
        rig.power("A", false);
        rig.blank(&["A"], false);
        rig.power("B", false);
        rig.blank(&["B"], false);
        rig.powered();
        rig.heads.pop();
        rig.show();
        rig.run(10);
        assert!(rig.powered().is_empty(), "blanking the last lit one is asking for the dark");
    }

    #[test]
    fn screens_an_idle_daemon_blanked_stay_blank() {
        let mut rig = Rig::with(&["A", "B"], Fake::default(), r#"{"A":{"enabled":false}}"#);
        rig.settle();
        rig.blank(&["B"], false);
        rig.run(10);
        assert!(rig.powered().is_empty() && rig.asked().is_empty());
    }

    #[test]
    fn an_undo_that_never_takes_is_given_up_after_a_minute() {
        let mut rig = Rig::new(&["A"]);
        rig.set("A", scale(2.0));
        rig.settle();
        rig.act(OutputsAction::Revert);
        assert_eq!(rig.refuse(40), 4, "at 0, 5, 15 and 30 s");
        assert!(rig.error().contains("still trying") && rig.journal());
        assert_eq!(rig.refuse(60), 1, "at 50 s");
        assert!(rig.error().contains("A did not change back to scale 1.000"), "{}", rig.error());
        assert!(!rig.journal() && rig.engine.undone() && rig.engine.wait(rig.now).is_none());
        rig.set("A", scale(1.5));
        rig.settle();
        assert_eq!(rig.error(), "");
    }

    #[test]
    fn a_new_change_inherits_nothing_from_an_undo_that_does_not_take() {
        for after in [2, 100] {
            let mut rig = Rig::new(&["A"]);
            rig.set("A", mode(LOW));
            rig.settle();
            rig.act(OutputsAction::Revert);
            rig.refuse(after);
            rig.set("A", scale(2.0));
            assert_eq!(rig.asked(), [ask("A", scale(2.0))]);
            rig.heads[0].scale = 2.0;
            rig.show();
            rig.answer(Outcome::Handled);
            rig.run(1);
            rig.act(OutputsAction::Revert);
            assert_eq!(rig.asked(), [ask("A", scale(1.0))], "back to what it showed, the mode included");
        }
    }

    #[test]
    fn a_refused_undo_ends_when_the_screen_shows_the_old_state() {
        let mut rig = Rig::new(&["A"]);
        rig.set("A", scale(2.0));
        rig.settle();
        rig.act(OutputsAction::Revert);
        rig.answer(Outcome::Refused);
        rig.heads[0].scale = 1.0;
        rig.show();
        rig.run(2);
        assert!(!rig.journal() && rig.error().is_empty());
        assert_eq!(rig.asked().len(), 1);
    }

    /// Any configuration lights a blanked screen on mango.
    #[test]
    fn an_undo_does_not_light_a_blanked_screen_where_it_would() {
        let mut rig = Rig::with(&["A"], Fake { silent_reload: true, ..Fake::default() }, "");
        rig.set("A", scale(2.0));
        rig.settle();
        rig.blank(&["A"], false);
        rig.act(OutputsAction::Revert);
        rig.run(80);
        assert!(rig.asked().is_empty() && rig.journal() && rig.engine.undone());
        rig.blank(&["A"], true);
        assert_eq!(rig.asked(), [ask("A", scale(1.0))]);
    }

    #[test]
    fn a_later_change_by_someone_else_ends_an_owed_undo() {
        for replugged in [true, false] {
            let mut rig = Rig::new(&["A", "B"]);
            rig.set("B", scale(2.0));
            rig.settle();
            if replugged {
                let unplugged = rig.heads.pop().unwrap();
                rig.show();
                rig.act(OutputsAction::Revert);
                assert!(rig.journal());
                rig.heads.push(Head { scale: 1.25, ..unplugged });
                rig.show();
            } else {
                rig.act(OutputsAction::Revert);
                rig.asked();
                rig.answer(Outcome::Refused);
                rig.heads[1].scale = 1.25;
                rig.show();
            }
            rig.run(20);
            assert!(rig.asked().is_empty() && !rig.journal() && rig.error().is_empty(), "{replugged}");
        }
    }

    #[test]
    fn an_edit_made_while_mantle_was_down_ends_the_undo_it_left() {
        let mut rig = Rig::new(&["A"]);
        rig.set("A", scale(2.0).or(mode(LOW)));
        rig.settle();
        let mut rig = restarted(rig);
        rig.heads[0].scale = 1.25;
        rig.show();
        assert_eq!(rig.asked(), [ask("A", mode(HIGH))], "only what still shows the unconfirmed change");
    }

    #[test]
    fn a_twin_that_arrives_does_not_take_over_the_undo() {
        let mut rig = Rig::new(&["B"]);
        rig.heads = vec![named("B", "S1")];
        rig.show();
        rig.set("B", scale(2.0));
        rig.settle();
        rig.heads.insert(0, named("A", "S1"));
        rig.show();
        assert!(rig.state().pending.is_some(), "the twin's scale is no answer");
        rig.act(OutputsAction::Revert);
        assert_eq!(rig.asked(), [ask("B", scale(1.0))]);
        rig.heads.pop();
        rig.show();
        rig.run(10);
        assert!(rig.asked().is_empty() && rig.journal(), "nor when the first one leaves");
    }

    #[test]
    fn a_screen_turned_off_after_its_request_timed_out_is_still_lit_again() {
        let mut rig = Rig::with(&["A", "B"], Fake::default(), r#"{"A":{"enabled":false}}"#);
        rig.asked();
        rig.answer(Outcome::Refused);
        rig.run(10);
        rig.heads[0].enabled = false;
        rig.show();
        rig.run(10);
        rig.asked();
        rig.heads.pop();
        rig.show();
        assert_eq!(rig.asked().last().and_then(|(_, change)| change.enabled), Some(true));
    }

    /// niri with the lid shut answers `ok`, lights nothing, and would store the undo.
    #[test]
    fn turning_on_a_screen_that_stays_off_is_not_undone_with_off() {
        let mut rig = Rig::new(&["A", "B"]);
        rig.heads[0].enabled = false;
        rig.show();
        rig.set("A", enabled(true));
        rig.asked();
        rig.answer(Outcome::Handled);
        rig.run(20);
        assert!(rig.error().contains("A: asked for on, got off"), "{}", rig.error());
        assert!(rig.asked().is_empty() && !rig.journal());
    }

    #[test]
    fn a_panel_that_was_off_at_start_gets_what_is_kept_when_it_lights() {
        let kept = r#"{"A":{"scale":2.0},"C":{"enabled":false,"scale":2.0}}"#;
        let mut rig = Rig::with(&[], Fake::default(), kept);
        rig.heads = vec![head("A"), head("B"), head("C")];
        rig.heads[0].enabled = false;
        rig.heads[2].enabled = false;
        rig.show();
        rig.engine.handle(Event::Reloaded, rig.now);
        rig.run(10);
        assert!(rig.asked().is_empty());
        rig.heads[0].enabled = true;
        rig.show();
        assert_eq!(rig.engine.screens.applied, [vec![ask("A", scale(2.0))]]);
        rig.settle();
        rig.run(6);
        rig.heads[2].enabled = true;
        rig.show();
        rig.run(10);
        assert!(rig.asked().is_empty(), "one kept off that was lit by hand, or by the lid, stays lit");
    }

    #[test]
    fn an_undo_is_proven_by_a_read_that_works() {
        let mut rig = Rig::new(&["A"]);
        rig.engine.screens.shown = Some(Ok(rig.heads.clone()));
        rig.set("A", scale(2.0));
        rig.act(OutputsAction::Revert);
        rig.engine.screens.shown = Some(Err(()));
        rig.answer(Outcome::Handled);
        rig.run(3);
        assert!(rig.journal(), "the old scale is only what was read before");
        rig.engine.screens.shown = Some(Ok(rig.heads.clone()));
        rig.run(1);
        assert!(!rig.journal());
    }

    #[test]
    fn an_unplugged_screen_does_not_hold_up_keep_for_the_others() {
        let mut rig = Rig::new(&["A", "B"]);
        rig.set("A", scale(2.0));
        rig.set("B", scale(2.0));
        rig.settle();
        let unplugged = rig.heads.pop().unwrap();
        rig.show();
        rig.act(OutputsAction::Keep);
        assert_eq!((rig.error(), rig.kept().keys().cloned().collect()), (String::new(), vec!["A".to_string()]));
        rig.heads.push(unplugged);
        rig.show();
        assert_eq!(rig.asked(), [ask("B", scale(1.0))]);
        rig.settle();
        rig.set("A", scale(1.5));
        rig.settle();
        rig.heads.remove(0);
        rig.show();
        rig.act(OutputsAction::Keep);
        assert!(rig.error().contains("A was unplugged") && rig.state().pending.is_some());
    }

    #[test]
    fn a_tool_that_insists_on_its_own_settings_wins_after_a_few_rounds() {
        let fake = Fake { silent_reload: true, ..Fake::default() };
        let mut rig = Rig::with(&["A"], fake, r#"{"A":{"scale":2.0}}"#);
        rig.settle();
        let mut rounds = 0;
        for _ in 0..20 {
            rig.heads[0].scale = 1.0;
            rig.show();
            rounds += rig.engine.screens.applied.len();
            rig.settle();
        }
        assert_eq!(rounds, 3);
        assert!(rig.error().contains("another program keeps changing A"), "{}", rig.error());
        rig.act(OutputsAction::Revert);
        rig.run(120);
        rig.heads[0].scale = 2.0;
        rig.show();
        rig.heads[0].scale = 1.0;
        rig.show();
        assert_eq!(rig.asked(), [ask("A", scale(2.0))], "a reload much later is not that");
    }

    #[test]
    fn an_undo_is_sent_again_when_the_monitor_changes_its_connector() {
        let mut rig = Rig::new(&[]);
        rig.heads = vec![named("A", "S1"), named("B", "S2")];
        rig.show();
        rig.set("A", scale(2.0));
        rig.settle();
        rig.act(OutputsAction::Revert);
        assert_eq!(rig.asked(), [ask("A", scale(1.0))]);
        (rig.heads[0].name, rig.heads[1].name) = ("B".into(), "A".into());
        rig.show();
        assert_eq!(rig.engine.screens.applied, [vec![ask("B", scale(1.0))]]);
        rig.settle();
        assert!(!rig.journal());
    }

    #[test]
    fn a_screen_that_owes_an_undo_is_not_asked_without_end_when_the_last_lit_one_leaves() {
        let mut rig = Rig::new(&["A", "B"]);
        rig.set("A", mode(LOW));
        rig.settle();
        std::fs::write(rig.kept_path(), r#"{"A":{"enabled":false}}"#).unwrap();
        rig.engine.handle(Event::Reloaded, rig.now);
        rig.settle();
        rig.act(OutputsAction::Revert);
        rig.asked();
        rig.heads.pop();
        rig.show();
        for _ in 0..5 {
            rig.answer(Outcome::Refused);
        }
        let asked = [ask("A", enabled(true).or(mode(LOW)).or(scale(1.0))), ask("A", enabled(true))];
        assert_eq!(rig.asked(), asked, "its last mode may be why it was refused");
        rig.heads[0].enabled = true;
        rig.show();
        assert_eq!(rig.asked(), [ask("A", scale(1.0).or(mode(HIGH)))], "now it can take its old mode");
    }

    #[test]
    fn an_undo_that_would_leave_only_dark_screens_waits_for_another_without_running_out() {
        let mut rig = Rig::new(&["A", "B"]);
        rig.heads[0].enabled = false;
        rig.show();
        rig.set("A", enabled(true));
        rig.settle();
        let other = rig.heads.pop().unwrap();
        rig.show();
        rig.act(OutputsAction::Revert);
        rig.run(90);
        assert!(rig.asked().is_empty() && rig.journal());
        assert_eq!(rig.error(), "", "nothing is late");
        rig.heads.push(other);
        rig.show();
        assert_eq!(rig.asked(), [ask("A", enabled(false))]);
    }

    #[test]
    fn a_screen_kept_off_lights_after_a_blanking_only_where_that_was_not_asked_for() {
        // niri tells nothing about power, so a request to blank all cannot be known to hold.
        for (power, asks, lights) in [(Some(true), "B", false), (Some(true), "all", false), (None, "all", true)] {
            let mut rig = Rig::with(&["A", "B"], Fake::default(), r#"{"A":{"enabled":false}}"#);
            rig.heads.iter_mut().for_each(|head| head.power = power);
            rig.settle();
            match asks {
                "all" => rig.act(OutputsAction::PowerAll { on: false }),
                name => rig.power(name, false),
            }
            rig.asked();
            rig.heads.pop();
            rig.show();
            assert_eq!(!rig.asked().is_empty(), lights, "{power:?} {asks}");
        }
    }

    #[test]
    fn blanked_screens_are_lit_in_turn_and_ever_later_until_one_lights() {
        let mut rig = Rig::new(&["A", "B", "C"]);
        rig.power("A", false);
        rig.power("B", false);
        rig.blank(&["A", "B"], false);
        rig.powered();
        rig.heads.pop();
        rig.show();
        rig.run(14);
        assert_eq!(rig.powered(), [("A".into(), true), ("B".into(), true)], "at 0 and 5 s");
        rig.run(2);
        assert_eq!(rig.powered(), [("A".into(), true)], "at 15 s");
    }

    #[test]
    fn a_change_that_lands_after_its_undo_was_refused_is_still_undone() {
        let mut rig = Rig::new(&["A"]);
        rig.set("A", scale(1.7));
        rig.act(OutputsAction::Revert);
        rig.answer(Outcome::Refused);
        rig.heads[0].scale = 1.6;
        rig.show();
        rig.run(2);
        assert!(rig.journal(), "1.6 is what the compositor made of it");
        rig.heads[0].scale = 1.0;
        rig.show();
        rig.run(2);
        assert!(!rig.journal());
    }

    #[test]
    fn a_refused_undo_of_a_change_that_never_showed_ends() {
        let mut rig = Rig::new(&["A"]);
        rig.set("A", scale(2.0));
        rig.act(OutputsAction::Revert);
        rig.answer(Outcome::Refused);
        rig.run(2);
        assert!(!rig.journal() && rig.engine.undone());
    }

    #[test]
    fn a_screen_plugged_back_in_with_new_settings_keeps_them_though_its_change_never_showed() {
        let mut rig = Rig::new(&["A", "B"]);
        rig.set("A", scale(2.0));
        rig.act(OutputsAction::Revert);
        rig.asked();
        let mut gone = rig.heads.remove(0);
        rig.show();
        gone.scale = 1.5;
        rig.heads.insert(0, gone);
        rig.show();
        rig.run(2);
        assert!(rig.asked().is_empty() && !rig.journal());
    }

    #[test]
    fn the_way_back_from_off_is_forgotten_once_the_screen_is_lit_again() {
        let mut rig = Rig::new(&["A", "B"]);
        rig.set("A", enabled(false));
        rig.settle();
        assert!(rig.journal());
        rig.act(OutputsAction::Revert);
        rig.settle();
        rig.run(2);
        assert!(rig.heads[0].enabled && !rig.journal());
    }

    #[test]
    fn a_change_made_during_an_undo_goes_back_to_its_goal_unless_that_was_refused() {
        for (answer, back) in [(None, HIGH), (Some(Outcome::Handled), HIGH), (Some(Outcome::Refused), LOW)] {
            let mut rig = Rig::new(&["A"]);
            rig.set("A", mode(LOW));
            rig.settle();
            rig.act(OutputsAction::Revert);
            answer.into_iter().for_each(|outcome| rig.answer(outcome));
            rig.set("A", mode(LOW).or(scale(2.0)));
            rig.settle();
            rig.act(OutputsAction::Revert);
            rig.obey();
            assert_eq!((rig.heads[0].mode, rig.heads[0].scale), (Some(back), 1.0), "{answer:?}");
        }
    }

    #[test]
    fn a_change_goes_back_to_what_showed_not_to_what_is_kept() {
        let mut rig = Rig::with(&["A"], Fake::default(), r#"{"A":{"scale":2.0}}"#);
        rig.settle();
        rig.run(10);
        rig.heads[0].scale = 1.5;
        rig.show();
        rig.set("A", scale(3.0));
        rig.settle();
        rig.act(OutputsAction::Revert);
        assert_eq!(rig.asked(), [ask("A", scale(1.5))]);
    }

    #[test]
    fn a_screen_someone_turned_off_during_a_countdown_stays_off() {
        let mut rig = Rig::new(&["A", "B"]);
        rig.set("A", scale(2.0));
        rig.settle();
        rig.heads[0].enabled = false;
        rig.show();
        rig.run(20);
        assert!(rig.asked().is_empty());
    }

    #[test]
    fn only_what_shows_the_old_or_the_asked_value_is_still_owed() {
        let other = Mode { width: 800, ..LOW };
        let back = mode(HIGH).or(scale(1.0));
        let owed = |asked: Change, enabled: bool, mode: Mode, scale: f64| {
            still_owed(back, asked, &Head { enabled, mode: Some(mode), scale, ..head("A") })
        };
        assert_eq!(owed(mode(LOW), true, LOW, 1.25), back, "the mode moved the scale");
        assert_eq!(owed(mode(LOW), true, other, 1.25), Change::default(), "someone else's mode and scale");
        assert_eq!(owed(mode(LOW), true, HIGH, 1.25), mode(HIGH), "someone else's scale");
        assert_eq!(owed(mode(LOW), true, other, 1.0), scale(1.0));
        assert_eq!(owed(mode(LOW), false, other, 1.25), back, "one that is off shows nothing");
    }

    #[test]
    fn keeping_a_screen_off_saves_that_beside_its_kept_scale() {
        let mut rig = Rig::with(&["A", "B"], Fake::default(), r#"{"A":{"scale":2.0}}"#);
        rig.settle();
        rig.set("A", enabled(false));
        rig.settle();
        rig.act(OutputsAction::Keep);
        assert_eq!(rig.kept()["A"], scale(2.0).or(enabled(false)).settings());
    }

    #[test]
    fn keeping_a_scale_on_a_screen_kept_off_leaves_it_kept_off() {
        let mut rig = Rig::with(&["A", "B"], Fake::default(), r#"{"A":{"enabled":false}}"#);
        rig.settle();
        rig.heads.pop();
        rig.show();
        rig.settle();
        rig.wait(6.0);
        rig.set("A", scale(2.0));
        rig.settle();
        rig.act(OutputsAction::Keep);
        assert_eq!(rig.kept()["A"], scale(2.0).or(enabled(false)).settings());
        rig.heads.push(head("B"));
        rig.show();
        assert_eq!(rig.asked().last().and_then(|(_, change)| change.enabled), Some(false));
    }

    /// Hyprland's nearest scale that gives 1920x1080 whole logical pixels.
    #[test]
    fn a_scale_rounded_far_still_counts_as_shown() {
        for (asked, got) in [(1.75, 5.0 / 3.0), (2.2, 2.0)] {
            let mut rig = Rig::new(&["A"]);
            rig.set("A", scale(asked));
            rig.heads[0].scale = got;
            rig.answer(Outcome::Handled);
            rig.show();
            rig.asked();
            rig.wait(6.0);
            assert_eq!((rig.error(), rig.asked()), (String::new(), vec![]), "{asked}");
            rig.act(OutputsAction::Keep);
            assert_eq!(rig.kept()["A"], scale(got).settings());
        }
    }

    #[test]
    fn screens_are_read_only_while_something_may_come() {
        let mut rig = Rig::new(&["A"]);
        rig.engine.screens.shown = Some(Ok(rig.heads.clone()));
        rig.run(6);
        let shows = |rig: &mut Rig, scale: f64| {
            rig.engine.screens.shown = Some(Ok(vec![Head { scale, ..head("A") }]));
            rig.wait(0.2);
            rig.state().outputs[0].scale == Some(scale)
        };
        assert!(!shows(&mut rig, 1.5), "idle");
        rig.engine.handle(Event::Stale, rig.now);
        assert!(shows(&mut rig, 1.5), "told to look again");
        rig.run(6);
        rig.set("A", scale(2.0));
        assert!(shows(&mut rig, 2.0));
        rig.run(2);
        rig.act(OutputsAction::Revert);
        rig.run(22);
        assert!(rig.engine.reread_until.is_none() && !rig.engine.undone());
        assert!(shows(&mut rig, 1.5), "an undo is owed");
    }

    #[test]
    fn a_user_who_tries_a_few_scales_is_not_another_program() {
        let fake = Fake { silent_reload: true, ..Fake::default() };
        let mut rig = Rig::with(&["A"], fake, r#"{"A":{"scale":2.0}}"#);
        rig.settle();
        for _ in 0..6 {
            rig.set("A", scale(1.0));
            rig.settle();
            assert_eq!(rig.error(), "");
            rig.act(OutputsAction::Revert);
            rig.settle();
        }
        assert_eq!(rig.heads[0].scale, 2.0);
    }

    /// xorshift64*: the same run for the same seed.
    struct Dice(u64);

    impl Dice {
        fn roll(&mut self, sides: usize) -> usize {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % sides
        }

        fn pick<T: Copy>(&mut self, from: &[T]) -> T {
            from[self.roll(from.len())]
        }
    }

    /// What a compositor does behind the engine's back.
    struct World {
        rig: Rig,
        dice: Dice,
        /// Every monitor as the compositor has it, unplugged ones too. `rig.heads` is what it last reported.
        live: Vec<Head>,
        plugged: Vec<bool>,
        /// Sent and not yet processed.
        queue: std::collections::VecDeque<(u64, Vec<(String, Change)>)>,
        /// Requests that timed out. They still take effect, before anything sent after them.
        late: Vec<Vec<(String, Change)>>,
        /// D was plugged in, so B is no longer known on another connector.
        twins: bool,
        silent: bool,
        /// Hyprland: screens are read, and a read may fail.
        read: bool,
        failing: bool,
        /// The compositor cannot show A's old mode again.
        stuck: bool,
        /// The config was saved; the screens follow within [`SETTLE`].
        reset: Option<Instant>,
        /// Since when an event is on its way. It takes less than [`PROVEN`].
        unreported: Option<Instant>,
        /// Someone else changed a screen in this step.
        meddled: bool,
        /// The screens the user blanked last, when that left none lit.
        dark: Vec<String>,
        log: Vec<String>,
    }

    /// D is B's twin.
    fn configured() -> Vec<Head> {
        // A's mode is a custom one, which the screen does not list.
        let custom = Mode { width: 2560, height: 1440, refresh: 75_000 };
        vec![Head { mode: Some(custom), ..named("A", "S1") }, named("B", "S2"), named("C", ""), named("D", "S2")]
    }

    fn shows(head: &Head) -> bool {
        head.enabled && head.power != Some(false)
    }

    /// What a compositor makes of a change.
    fn carry_out(live: &mut [Head], plugged: &[bool], changes: &[(String, Change)], silent: bool, stuck: bool) {
        for (name, change) in changes {
            let Some(at) = live.iter().position(|head| head.name == *name).filter(|at| plugged[*at]) else { continue };
            let head = &mut live[at];
            let shown = |mode: &Mode| !stuck || head.modes.contains(mode);
            head.mode = change.mode.map(|mode| if shown(&mode) { mode } else { HIGH }).or(head.mode);
            // One near enough to what was asked, one that is not.
            let rounded = |scale: f64| [(1.3, 1.333), (1.4, 1.6)].into_iter().find(|(asked, _)| *asked == scale);
            head.scale = change.scale.map_or(head.scale, |scale| rounded(scale).map_or(scale, |(_, made)| made));
            if change.enabled == Some(true) && !head.enabled {
                head.power = Some(true);
            }
            head.enabled = change.enabled.unwrap_or(head.enabled);
        }
        if silent {
            live.iter_mut().for_each(|head| head.power = Some(true));
        }
    }

    impl World {
        fn new(seed: u64) -> Self {
            let (silent, read) = (seed % 3 == 1, seed % 3 == 2);
            let mut rig = Rig::with(&[], Fake { silent_reload: silent, ..Fake::default() }, "");
            rig.engine.screens.shown = read.then(|| Ok(Vec::new()));
            let mut world = Self {
                rig,
                dice: Dice(1),
                live: configured(),
                plugged: vec![true, true, true, false],
                queue: Default::default(),
                late: Vec::new(),
                twins: false,
                silent,
                read,
                failing: false,
                stuck: seed.is_multiple_of(5),
                reset: None,
                unreported: None,
                meddled: false,
                dark: Vec::new(),
                log: Vec::new(),
            };
            world.report();
            world
        }

        fn connected(&self) -> Vec<Head> {
            self.live.iter().zip(&self.plugged).filter(|(_, plugged)| **plugged).map(|(head, _)| head.clone()).collect()
        }

        /// The screens changed. A read says so at once, an event a little later.
        fn moved(&mut self) {
            self.unreported.get_or_insert(self.rig.now);
            if self.read {
                self.rig.engine.screens.shown = Some(if self.failing { Err(()) } else { Ok(self.connected()) });
            }
        }

        /// What the engine sent since the last look joins the queue; blanking is done at once.
        fn collect(&mut self) {
            let ticket = self.rig.engine.screens.ticket;
            let sent = std::mem::take(&mut self.rig.engine.screens.applied);
            let first = ticket + 1 - sent.len() as u64;
            self.queue.extend(sent.into_iter().enumerate().map(|(n, changes)| (first + n as u64, changes)));
            for (name, on) in self.rig.powered() {
                let at = self.live.iter().position(|head| head.name == name).unwrap();
                if self.plugged[at] && self.live[at].enabled {
                    self.live[at].power = Some(on);
                    self.moved();
                }
            }
        }

        fn report(&mut self) {
            self.unreported = None;
            self.rig.heads = self.connected();
            self.moved();
            self.unreported = None;
            self.rig.show();
        }

        fn carry_out(&mut self, changes: &[(String, Change)]) {
            carry_out(&mut self.live, &self.plugged, changes, self.silent, self.stuck);
            self.moved();
        }

        fn catch_up(&mut self) {
            for changes in std::mem::take(&mut self.late) {
                self.carry_out(&changes);
            }
        }

        fn process(&mut self, outcome: Outcome, times_out: bool) {
            let Some((ticket, changes)) = self.queue.pop_front() else { return };
            if outcome == Outcome::Refused && times_out {
                self.late.push(changes);
            } else {
                self.catch_up();
                if outcome == Outcome::Handled {
                    self.carry_out(&changes);
                }
            }
            self.rig.engine.handle(Event::Done(ticket, outcome), self.rig.now);
        }

        fn plug(&mut self, at: usize, plugged: bool) {
            if plugged && !self.plugged[at] {
                // Whatever arrived before the cable did was done before.
                while !self.queue.is_empty() {
                    self.process(Outcome::Handled, false);
                    self.collect();
                }
                self.catch_up();
                // mango re-reads its rules for a new screen; the others remember.
                if self.silent {
                    self.live[at] = self.config(at);
                }
                self.live[at].power = Some(true);
            }
            self.plugged[at] = plugged;
            self.twins |= self.plugged[3];
            self.moved();
        }

        /// What the compositor's config says of a monitor, on the connector it is on now.
        fn config(&self, at: usize) -> Head {
            Head { name: self.live[at].name.clone(), ..configured().remove(at) }
        }

        fn reload(&mut self) {
            (self.reset, self.meddled) = (None, true);
            for at in 0..self.live.len() {
                self.live[at] = Head { power: self.live[at].power, ..self.config(at) };
            }
            self.moved();
        }

        fn restart(&mut self) {
            // What the dead one sent may or may not have been processed.
            while !self.queue.is_empty() {
                let outcome = self.dice.pick(&[Outcome::Handled, Outcome::Refused]);
                self.process(outcome, false);
                std::mem::take(&mut self.rig.engine.screens.applied);
            }
            self.catch_up();
            self.failing = false;
            self.report();
            self.collect();
            self.queue.clear();
            let fake = Fake { silent_reload: self.silent, ..Fake::default() };
            let now = self.rig.now;
            let journal = self.rig.dir.path().join("journal");
            // The lock goes with the old one, so it is dropped first.
            self.rig.engine.journal = Journal::recover("/nonexistent/journal".into(), String::new()).0;
            self.rig.engine = Engine::new(fake, journal, "here".into(), now);
            self.report();
            self.rig.open();
        }

        fn blank(&mut self, action: OutputsAction) {
            self.log.push(format!("{action:?}"));
            self.failing = false;
            self.report();
            self.collect();
            let on = matches!(action, OutputsAction::Power { on: true, .. } | OutputsAction::PowerAll { on: true });
            self.rig.act(action);
            if self.rig.engine.screens.powered.is_empty() {
                return;
            }
            self.collect();
            self.report();
            self.collect();
            let sent = self.queue.iter().map(|(_, changes)| changes).chain(&self.late).flatten();
            let leaving: Vec<_> =
                sent.filter(|(_, change)| change.enabled == Some(false)).map(|(name, _)| name).collect();
            let lit = self.connected().iter().any(|head| shows(head) && !leaving.contains(&&head.name));
            if !lit {
                let enabled = self.connected().into_iter().filter(|head| head.enabled);
                self.dark = enabled.map(|head| head.name).collect();
            } else if on {
                self.dark.clear();
            }
        }

        fn wait(&mut self, seconds: f64) {
            let then = self.rig.now + Duration::from_secs_f64(seconds);
            if self.reset.is_some_and(|by| then >= by) {
                self.reload();
            }
            if self.unreported.is_some_and(|since| then >= since + PROVEN) {
                self.report();
                self.collect();
            }
            self.rig.wait(seconds);
        }

        fn stir(&mut self) {
            let name = self.dice.pick(&["A", "B", "C", "D"]);
            let at = self.dice.roll(4);
            let step = self.dice.roll(22);
            self.log.push(format!("{step} {name} {at}"));
            match step {
                0..=3 => {
                    let change = match self.dice.roll(5) {
                        0 => mode(self.dice.pick(&[LOW, HIGH])),
                        1 => scale(self.dice.pick(&[1.0, 1.25, 1.3, 1.4, 2.0])),
                        2 => mode(LOW).or(scale(1.5)),
                        3 => enabled(false),
                        _ => enabled(true),
                    };
                    self.log.push(describe(&change));
                    self.rig.set(name, change);
                }
                4 => self.rig.act(OutputsAction::Keep),
                5 => self.rig.act(OutputsAction::Revert),
                6 => self.plug(at, false),
                7 => self.plug(at, true),
                8..=9 => {
                    let outcome =
                        self.dice.pick(&[Outcome::Handled, Outcome::Handled, Outcome::Refused, Outcome::Stale]);
                    let times_out = self.dice.roll(2) == 0;
                    self.log.push(format!("{outcome:?} {times_out}"));
                    self.process(outcome, times_out);
                }
                10..=11 => self.report(),
                12 => {
                    self.reset = Some(self.rig.now + SETTLE);
                    if !self.silent {
                        self.rig.engine.handle(Event::Reloaded, self.rig.now);
                    }
                }
                13 if self.reset.is_some() => self.reload(),
                13 => self.catch_up(),
                14 => {
                    self.failing = !self.failing;
                    self.moved();
                }
                15 => self.restart(),
                // Another tool. Nothing else here gives a screen that scale.
                16 if self.plugged[at] => {
                    self.live[at].scale = 1.75;
                    self.meddled = true;
                    self.live[at].enabled |= name == "A";
                    self.moved();
                }
                17 => {
                    let on = self.dice.roll(2) == 0;
                    self.blank(OutputsAction::Power { name: name.into(), on });
                }
                18 => {
                    let on = self.dice.roll(2) == 0;
                    self.blank(OutputsAction::PowerAll { on });
                }
                19 if self.plugged[0] && self.plugged[1] && !self.twins && !self.failing => {
                    // The two monitors with a serial of their own change places.
                    while !self.queue.is_empty() {
                        self.process(Outcome::Handled, false);
                        self.collect();
                    }
                    self.catch_up();
                    let (first, second) = (self.live[0].name.clone(), self.live[1].name.clone());
                    (self.live[0].name, self.live[1].name) = (second, first);
                    self.report();
                }
                20 => self.rest(),
                _ => {
                    let seconds = self.dice.pick(&[0.2, 1.0, 5.0, 16.0]);
                    self.log.push(format!("{seconds} s"));
                    self.wait(seconds);
                }
            }
            self.collect();
        }

        /// The undo each monitor is owed.
        fn owed(&self) -> Vec<Option<Debt>> {
            let owed = |head: &Head| {
                self.rig.engine.undo.iter().find(|undo| {
                    let mut monitor = undo.debt.monitor.clone();
                    if head.serial == "S1" {
                        monitor.follow(std::slice::from_ref(head));
                    }
                    monitor.is(head)
                })
            };
            self.live.iter().map(|head| owed(head).map(|undo| undo.debt.clone())).collect()
        }

        /// Runs `step`, and checks that an undo it ended was over: whatever was sent before, the screen does
        /// not show the unconfirmed change.
        fn checked(&mut self, step: impl FnOnce(&mut Self)) {
            let (owed, last) = (self.owed(), self.rig.engine.ticket);
            let meddled = std::mem::take(&mut self.meddled);
            step(self);
            let clean = !self.meddled;
            self.meddled |= meddled;
            if !clean {
                return;
            }
            let engine = &self.rig.engine;
            if engine.error.as_ref().is_some_and(|error| error.contains("did not change back")) {
                return;
            }
            let mut live = self.live.clone();
            let sent = self.queue.iter().filter(|(ticket, _)| *ticket <= last).map(|(_, changes)| changes);
            for changes in self.late.iter().chain(sent) {
                carry_out(&mut live, &self.plugged, changes, self.silent, self.stuck);
            }
            for ((at, debt), still) in owed.into_iter().enumerate().zip(self.owed()) {
                let head = &live[at];
                let taken_over = still.is_some() || engine.asked(head).is_some();
                let Some(debt) = debt.filter(|_| !taken_over) else { continue };
                // To the engine a twin plugged in while the first one is gone is that one, moved.
                if !self.plugged[at] && head.serial == "S2" {
                    continue;
                }
                assert!(self.plugged[at], "forgot what an unplugged screen is owed: {debt:?}, {}", self.context());
                let rest = still_owed(debt.back, debt.asked, head);
                assert!(rest.holds(head), "ended early: {debt:?}, {}", self.context());
            }
        }

        fn context(&self) -> String {
            format!("{:?}\n{:?} {:?}", self.log, self.live, self.plugged)
        }

        /// Nothing goes wrong any more; runs until the engine has nothing left to do. Then some screen is lit.
        fn rest(&mut self) {
            self.failing = false;
            for _ in 0..3000 {
                self.checked(|world| {
                    for sent in 0.. {
                        if world.queue.is_empty() {
                            break;
                        }
                        assert!(sent < 100, "every answer brings a request: {}", world.context());
                        world.process(Outcome::Handled, false);
                        world.collect();
                    }
                    world.catch_up();
                    world.report();
                    world.collect();
                });
                match self.rig.engine.wait(self.rig.now) {
                    None if self.queue.is_empty() && self.reset.is_none() && self.unreported.is_none() => {
                        let lit: Vec<_> = self.connected().into_iter().filter(shows).collect();
                        if lit.iter().any(|head| self.dark.contains(&head.name)) {
                            self.dark.clear();
                        }
                        let asked = !self.dark.is_empty() || !self.plugged.contains(&true);
                        assert!(!lit.is_empty() || asked, "all dark, {}", self.context());
                        return;
                    }
                    wait => {
                        let wait = wait.unwrap_or(TICK).as_secs_f64();
                        self.checked(|world| {
                            world.wait(wait);
                            world.collect();
                        });
                    }
                }
            }
            panic!("never at rest: {}", self.context());
        }
    }

    /// The compositor delays, refuses, times out, rounds and cancels, cables come and go, configs reload,
    /// other tools interfere, screens are blanked, the Supervisor dies. No undo ends early, and whenever that
    /// settles some screen is lit. In the end every screen is as its config and the kept file say, and
    /// pulling cables never leaves the user in the dark.
    fn survives(seed: u64, steps: &[u64]) {
        let mut world = World::new(seed);
        for step in steps {
            // Each step rolls its own dice, so a failing run can be shortened.
            world.dice = Dice((seed * 1000 + step + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            world.checked(World::stir);
        }
        world.blank(OutputsAction::PowerAll { on: true });
        world.rig.act(OutputsAction::Revert);
        world.collect();
        (0..4).for_each(|at| world.plug(at, true));
        world.rest();
        assert!(world.rig.engine.undo.is_empty() && world.rig.engine.undone(), "still owed, {}", world.context());
        // The config as it is, and every cable once more, so what is kept is due on each screen.
        (0..4).for_each(|at| world.plug(at, false));
        world.report();
        world.collect();
        world.rest();
        world.reload();
        (0..4).for_each(|at| world.plug(at, true));
        world.rest();

        assert!(world.rig.engine.undone(), "still owed, {}", world.context());
        let kept = world.rig.kept();
        let config: Vec<_> = (0..4).map(|at| world.config(at)).collect();
        let kept_on = |head: &Head| {
            let kept = kept.get(&head.id(&config)).cloned().unwrap_or_default();
            Change::resolve(head, &kept).unwrap()
        };
        let all_kept_off = config.iter().all(|head| kept_on(head).enabled == Some(false));
        for (live, config) in world.live.iter().zip(&config) {
            let as_configured = Change { mode: config.mode, scale: Some(config.scale), enabled: Some(true) };
            let mut should = kept_on(config).or(as_configured);
            if all_kept_off {
                should.enabled = None;
            }
            assert!(should.holds(live), "{} should be {}, {}", live.name, describe(&should), world.context());
        }
        for _ in 0..4 {
            let stays = world.dice.roll(4);
            (0..4).for_each(|at| world.plug(at, at == stays));
            if world.dice.roll(2) == 0 {
                world.restart();
                world.collect();
            }
            world.rest();
            (0..4).for_each(|at| world.plug(at, true));
            world.rest();
        }
    }

    #[test]
    fn whatever_happens_no_undo_is_lost_and_some_screen_is_lit() {
        for seed in 0..800 {
            let fails = |steps: &[u64]| std::panic::catch_unwind(|| survives(seed, steps)).is_err();
            let mut steps: Vec<u64> = (0..40).collect();
            if !fails(&steps) {
                continue;
            }
            // Leaves out whatever the failure does not need.
            while let Some(at) = (0..steps.len()).find(|at| {
                let mut fewer = steps.clone();
                fewer.remove(*at);
                fails(&fewer)
            }) {
                steps.remove(at);
            }
            survives(seed, &steps);
        }
    }
}
