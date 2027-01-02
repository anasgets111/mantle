//! Lock-state monitoring for `mantle.keyboard` (ADR-0446). The sysfs lock LEDs of every keyboard are
//! the source. They announce no change, so they are polled, and read at once on `EV_LED` where this user
//! can open the input device. That stream alone is not enough: under a key remapper's grab it is silent.

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use shared::state::keyboard::KeyboardState;
use shared::{debug, error};
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::Instant;

use super::super::{read_attr, read_parsed, udev_watch};
use crate::task::AbortOnDrop;

/// How often the LEDs are read, and how long they must hold still after a keyboard came or went.
const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// How long a changed LED must keep its new state to count. The kernel turns a keyboard's LEDs off a few
/// milliseconds before it removes them (`led_classdev_unregister`), which is no press.
const HOLD: Duration = Duration::from_millis(50);

/// Where the kernel lists LEDs, input devices and event nodes.
struct Roots {
    leds: PathBuf,
    inputs: PathBuf,
    nodes: PathBuf,
}

/// Caps, num and scroll lock. `None` is an LED that cannot be read: the keyboard has none, or is being
/// added or removed.
type Locks = [Option<bool>; 3];

/// A keyboard with a Caps Lock LED.
struct Keyboard {
    /// The `N` of its `inputN`. The kernel counts up and never reuses one.
    id: u64,
    /// Its LEDs as last read.
    locks: Locks,
    /// Whether its LEDs held still since it appeared.
    settled: bool,
    /// Its `EV_LED` stream, or `None` until its event node opens.
    stream: Option<AbortOnDrop>,
}

/// `leds_root` directories ending in `::<suffix>`, sorted by name so the pick does not follow
/// `read_dir` order; LED-class names are `<device>::<function>`.
pub(super) fn find_leds(leds_root: &Path, suffix: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(leds_root) else { return Vec::new() };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(suffix))
        .map(|entry| entry.path())
        .collect();
    dirs.sort();
    dirs
}

/// Every keyboard's LEDs, oldest keyboard first. `max_brightness` need not be `1`, so any nonzero
/// value is on.
fn read_keyboards(leds_root: &Path) -> Vec<(u64, Locks)> {
    let mut keyboards: Vec<(u64, Locks)> = find_leds(leds_root, "::capslock")
        .iter()
        .filter_map(|caps| {
            let id = caps.file_name()?.to_str()?.strip_prefix("input")?.strip_suffix("::capslock")?.parse().ok()?;
            let locks = ["capslock", "numlock", "scrolllock"].map(|function| {
                let led = leds_root.join(format!("input{id}::{function}"));
                Some(read_parsed::<i64>(&led, "brightness")? != 0)
            });
            Some((id, locks))
        })
        .collect();
    keyboards.sort();
    keyboards
}

/// The ids of every input device, keyboard or not.
fn read_inputs(inputs_root: &Path) -> Vec<u64> {
    let Ok(entries) = std::fs::read_dir(inputs_root) else { return Vec::new() };
    let id = |name: &std::ffi::OsStr| name.to_str()?.strip_prefix("input")?.parse().ok();
    let mut inputs: Vec<u64> = entries.flatten().filter_map(|entry| id(&entry.file_name())).collect();
    inputs.sort();
    inputs
}

/// Whether an input device has LEDs, lock LEDs or not: what makes the kernel reset every keyboard's.
fn has_leds(inputs_root: &Path, id: u64) -> bool {
    const EV_LED_BIT: u64 = 1 << EV_LED;
    let events = read_attr(&inputs_root.join(format!("input{id}/capabilities")), "ev");
    events.and_then(|bits| u64::from_str_radix(&bits, 16).ok()).is_some_and(|bits| bits & EV_LED_BIT != 0)
}

struct Keyboards {
    roots: Roots,
    /// Oldest first.
    known: Vec<Keyboard>,
    inputs: Vec<u64>,
    /// Set after a keyboard came or went, until the LEDs held still: when they last changed.
    unsettled: Option<Instant>,
    /// Changed LEDs of each known keyboard that did not count yet, and since when they look like this.
    held: Option<(Instant, Vec<Locks>)>,
}

impl Keyboards {
    /// The keyboards there at the start. They can disagree: the newest is the one whose LEDs the
    /// compositor set last, so it is stored last.
    fn new(roots: Roots, state: &Mutex<KeyboardState>) -> Self {
        let now = read_keyboards(&roots.leds);
        for (_, locks) in &now {
            store_locks(state, *locks);
        }
        let known = now.into_iter().map(|(id, locks)| Keyboard { id, locks, settled: true, stream: None }).collect();
        Self { known, inputs: read_inputs(&roots.inputs), unsettled: None, held: None, roots }
    }

    /// Reads every keyboard again and publishes what changed. Whether a lock did.
    ///
    /// A lock changes when any keyboard's LED does and keeps it for [`HOLD`]: a compositor writes a
    /// change to all of them, and one whose LED was wrong already stays silent.
    ///
    /// Not around a hotplug. For a new keyboard the kernel sets the LEDs of every keyboard to the text
    /// console's locks (`kbd_start` in `drivers/tty/vt/keyboard.c`), and the compositor then corrects at
    /// most the new one. So until the LEDs held still, the locks stay as they were. Only with no
    /// keyboard left from before do the LEDs say what the locks are now.
    fn look(&mut self, state: &Mutex<KeyboardState>, at: Instant) -> bool {
        // In this order: the kernel lists a device before it touches the LEDs, so a look that reads
        // them changed also sees why.
        let now = read_keyboards(&self.roots.leds);
        let inputs = read_inputs(&self.roots.inputs);
        let same_keyboards = now.iter().map(|(id, _)| id).eq(self.known.iter().map(|keyboard| &keyboard.id));
        let added = inputs.iter().filter(|id| !self.inputs.contains(id));
        let plugged = !same_keyboards || added.into_iter().any(|id| has_leds(&self.roots.inputs, *id));
        self.inputs = inputs;

        let mut before = std::mem::take(&mut self.known);
        let mut moved = Vec::new();
        for (id, locks) in now {
            let keyboard = match before.iter().position(|keyboard| keyboard.id == id) {
                Some(at) => {
                    let keyboard = before.swap_remove(at);
                    let was = keyboard.locks;
                    moved.push(std::array::from_fn(|i| locks[i].filter(|on| was[i].is_some_and(|was| was != *on))));
                    // An LED that cannot be read keeps its last state, to compare the next read with.
                    let locks = std::array::from_fn(|i| locks[i].or(was[i]));
                    Keyboard { locks, ..keyboard }
                }
                None => Keyboard { id, locks, settled: false, stream: None },
            };
            self.known.push(keyboard);
        }

        let still = !plugged && moved.iter().all(|locks: &Locks| *locks == [None; 3]);
        let held = self.held.take();
        let mut changed = false;
        match self.unsettled {
            None if still => {}
            None if !plugged => {
                let since = held.filter(|(_, before)| *before == moved).map_or(at, |(since, _)| since);
                if at.duration_since(since) >= HOLD {
                    for locks in moved {
                        changed |= store_locks(state, locks);
                    }
                } else {
                    // Back to the state before, so the next look sees the change again.
                    for (keyboard, locks) in self.known.iter_mut().zip(&moved) {
                        keyboard.locks = std::array::from_fn(|i| locks[i].map(|on| !on).or(keyboard.locks[i]));
                    }
                    self.held = Some((since, moved));
                }
            }
            Some(since) if still => {
                if at.duration_since(since) >= POLL_INTERVAL {
                    self.unsettled = None;
                    if !self.known.iter().any(|keyboard| keyboard.settled) {
                        for keyboard in &self.known {
                            changed |= store_locks(state, keyboard.locks);
                        }
                    }
                    self.known.iter_mut().for_each(|keyboard| keyboard.settled = true);
                }
            }
            _ => self.unsettled = Some(at),
        }
        changed
    }

    /// Streams the keyboards that have none yet. Whether one opened.
    fn open_streams(&mut self, wake: &UnboundedSender<()>) -> bool {
        let mut opened = false;
        for keyboard in self.known.iter_mut().filter(|keyboard| keyboard.stream.is_none()) {
            match open_event_node(&self.roots, keyboard.id) {
                Ok(fd) => {
                    keyboard.stream = Some(AbortOnDrop(crate::task::spawn(pump_leds(fd, wake.clone()))));
                    opened = true;
                }
                Err(err) => {
                    debug!("only polling the lock LEDs of input{}; cannot open its event node: {err}", keyboard.id)
                }
            }
        }
        opened
    }
}

/// Stores the locks given and nothing else, so a layout or backlight another task wrote meanwhile
/// stands. Whether a lock changed.
fn store_locks(state: &Mutex<KeyboardState>, locks: Locks) -> bool {
    let mut guard = state.lock().expect("mutex poisoned");
    let state = &mut *guard;
    let mut changed = false;
    for (lock, on) in [&mut state.caps_lock, &mut state.num_lock, &mut state.scroll_lock].into_iter().zip(locks) {
        if let Some(on) = on {
            changed |= std::mem::replace(lock, on) != on;
        }
    }
    changed
}

/// From `linux/input-event-codes.h`.
const EV_SYN: u16 = 0x00;
const SYN_DROPPED: u16 = 0x03;
const EV_LED: u16 = 0x11;

const INPUT_EVENT_SIZE: usize = std::mem::size_of::<libc::input_event>();

/// Whether the LEDs may have changed: an `EV_LED`, or a `SYN_DROPPED` that may have lost one.
fn touches_leds(packet: &[u8; INPUT_EVENT_SIZE]) -> bool {
    const TYPE: usize = std::mem::offset_of!(libc::input_event, type_);
    const CODE: usize = std::mem::offset_of!(libc::input_event, code);
    let event_type = u16::from_ne_bytes([packet[TYPE], packet[TYPE + 1]]);
    let code = u16::from_ne_bytes([packet[CODE], packet[CODE + 1]]);
    event_type == EV_LED || (event_type, code) == (EV_SYN, SYN_DROPPED)
}

/// Opens the `eventN` node of keyboard `id`.
fn open_event_node(roots: &Roots, id: u64) -> io::Result<AsyncFd<File>> {
    let device = roots.leds.join(format!("input{id}::capslock/device"));
    let node = std::fs::read_dir(device)?
        .flatten()
        .map(|entry| entry.file_name())
        .find(|name| name.to_string_lossy().starts_with("event"))
        .ok_or(io::ErrorKind::NotFound)?;
    let file = File::options().read(true).custom_flags(libc::O_NONBLOCK).open(roots.nodes.join(node))?;
    // SAFETY: the AsyncFd owns the file, so its fd stays open and unchanged until the AsyncFd drops.
    Ok(unsafe { AsyncFd::register(file) }?)
}

/// Sends a wake after each read that touched the LEDs, until the fd ends, which unplugging the
/// keyboard does with `ENODEV`.
async fn pump_leds(fd: AsyncFd<File>, wake: UnboundedSender<()>) {
    let ended = loop {
        let mut ready = match fd.readable().await {
            Ok(ready) => ready,
            Err(err) => break err,
        };
        let mut buf = [0u8; INPUT_EVENT_SIZE * 32];
        match ready.try_io(|fd| fd.get_ref().read(&mut buf)) {
            Ok(Ok(0)) => break io::ErrorKind::UnexpectedEof.into(),
            // The kernel returns whole events only, so `as_chunks` leaves no remainder.
            Ok(Ok(n)) => {
                if buf[..n].as_chunks().0.iter().any(touches_leds) && wake.send(()).is_err() {
                    return;
                }
            }
            Ok(Err(err)) => break err,
            Err(_would_block) => {}
        }
    };
    debug!("evdev LED stream ended: {ended}");
}

/// Sends a wake on every uevent of an input device or LED: a new keyboard has both.
async fn pump_uevents(wake: UnboundedSender<()>) {
    let watched = async {
        let mut watch = udev_watch(&["input", "leds"])?;
        loop {
            let mut guard = watch.readable_mut().await?;
            for _event in guard.get_inner().iter() {}
            guard.clear_ready();
            if wake.send(()).is_err() {
                return io::Result::Ok(());
            }
        }
    };
    if let Err(err) = watched.await {
        error!("the udev input watch failed ({err}); a keyboard plugged in without another one may go unseen");
    }
}

/// Looks at the keyboards after each wake, every [`POLL_INTERVAL`] while there are any, and [`HOLD`]
/// after an LED changed.
async fn follow(
    mut keyboards: Keyboards,
    state: &Mutex<KeyboardState>,
    events: &UnboundedSender<()>,
    (wake, mut woken): (UnboundedSender<()>, UnboundedReceiver<()>),
) {
    let mut polled = false;
    loop {
        if keyboards.look(state, Instant::now()) && events.send(()).is_err() {
            return;
        }
        // Only after a wake, so a node this user may not open is not tried on every poll. A change
        // between the look and the open woke nobody, so look again.
        if !polled && keyboards.open_streams(&wake) {
            continue;
        }
        let poll = keyboards.unsettled.is_some() || !keyboards.known.is_empty();
        let pause = if keyboards.held.is_some() { HOLD } else { POLL_INTERVAL };
        polled = tokio::select! {
            _ = woken.recv() => {
                while woken.try_recv().is_ok() {}
                false
            }
            () = tokio::time::sleep(pause), if poll => true,
        };
    }
}

pub(super) fn watch_locks(leds_root: &Path, state: Arc<Mutex<KeyboardState>>, events: UnboundedSender<()>) {
    let roots = Roots { leds: leds_root.into(), inputs: "/sys/class/input".into(), nodes: "/dev/input".into() };
    // Read before the first snapshot, so it never starts at `false`.
    let keyboards = Keyboards::new(roots, &state);
    let (wake, woken) = unbounded_channel();
    crate::task::spawn(pump_uevents(wake.clone()));
    crate::task::spawn(async move { follow(keyboards, &state, &events, (wake, woken)).await });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::test_support::within;

    const OFF: Locks = [Some(false); 3];
    const CAPS: Locks = [Some(true), Some(false), Some(false)];
    const NUM: Locks = [Some(false), Some(true), Some(false)];
    const BOTH: Locks = [Some(true), Some(true), Some(false)];
    const LEDS: [&str; 3] = ["capslock", "numlock", "scrolllock"];

    /// Sets the LEDs of `input<id>`, adding them if need be.
    fn set(root: &Path, id: u64, locks: Locks) {
        for (function, on) in LEDS.into_iter().zip(locks) {
            let Some(on) = on else { continue };
            let led = root.join(format!("input{id}::{function}"));
            std::fs::create_dir_all(&led).unwrap();
            std::fs::write(led.join("brightness"), if on { "1\n" } else { "0\n" }).unwrap();
        }
    }

    /// Adds `input<id>` with the event types `ev`, before any LED.
    fn add_input(root: &Path, id: u64, ev: &str) {
        let capabilities = root.join(format!("input{id}/capabilities"));
        std::fs::create_dir_all(&capabilities).unwrap();
        std::fs::write(capabilities.join("ev"), format!("{ev}\n")).unwrap();
    }

    /// Adds `input<id>` as the kernel does: every keyboard's LEDs go to the text console's locks, off.
    fn plug(root: &Path, id: u64) {
        add_input(root, id, "120013");
        for (other, _) in read_keyboards(root) {
            set(root, other, OFF);
        }
        set(root, id, OFF);
    }

    fn unplug(root: &Path, id: u64) {
        for function in LEDS {
            std::fs::remove_dir_all(root.join(format!("input{id}::{function}"))).unwrap();
        }
        std::fs::remove_dir_all(root.join(format!("input{id}"))).unwrap();
    }

    /// One directory as all three [`Roots`], and what was published from it.
    struct Desk {
        root: tempfile::TempDir,
        state: Mutex<KeyboardState>,
        keyboards: Keyboards,
        now: Instant,
    }

    impl Desk {
        fn new(keyboards: &[(u64, Locks)]) -> Self {
            let root = tempfile::tempdir().unwrap();
            for (id, _) in keyboards {
                plug(root.path(), *id);
            }
            keyboards.iter().for_each(|(id, locks)| set(root.path(), *id, *locks));
            let state = Mutex::default();
            let path = || root.path().to_path_buf();
            let keyboards = Keyboards::new(Roots { leds: path(), inputs: path(), nodes: path() }, &state);
            Self { root, state, keyboards, now: Instant::now() }
        }

        fn set(&self, id: u64, locks: Locks) {
            set(self.root.path(), id, locks);
        }

        /// Whether a look at once, or after the poll interval, published a change, and the locks after
        /// it. Looks again after [`HOLD`] as [`follow`] does.
        fn look(&mut self, polled: bool) -> (bool, Locks) {
            self.now += if polled { POLL_INTERVAL } else { Duration::ZERO };
            let mut changed = self.keyboards.look(&self.state, self.now);
            if self.keyboards.held.is_some() {
                assert!(!changed);
                self.now += HOLD;
                changed = self.keyboards.look(&self.state, self.now);
            }
            (changed, self.locks())
        }

        fn locks(&self) -> Locks {
            let state = self.state.lock().unwrap();
            [state.caps_lock, state.num_lock, state.scroll_lock].map(Some)
        }
    }

    #[test]
    fn a_keyboard_added_beside_another_changes_no_lock() {
        let mut desk = Desk::new(&[(4, NUM), (25, NUM)]);
        // `input100` sorts before `input4` as text, `input99` after it.
        for (old, new) in [(25, 99), (99, 100)] {
            unplug(desk.root.path(), old);
            assert_eq!(desk.look(false), (false, NUM));
            plug(desk.root.path(), new);
            assert_eq!(desk.look(false), (false, NUM), "the kernel turned every LED off");
            desk.set(new, NUM);
            assert_eq!(desk.look(true), (false, NUM), "niri corrects the new keyboard only");
            assert_eq!(desk.look(true), (false, NUM));
        }
        desk.set(100, OFF);
        assert_eq!(desk.look(true), (true, OFF), "Num Lock pressed: the other LED was off already");
        desk.set(4, NUM);
        desk.set(100, NUM);
        assert_eq!(desk.look(true), (true, NUM));
    }

    #[test]
    fn leds_reset_for_a_keyboard_whose_own_are_not_there_yet_change_no_lock() {
        let mut desk = Desk::new(&[(4, NUM)]);
        add_input(desk.root.path(), 5, "120013");
        desk.set(4, OFF);
        assert_eq!(desk.look(false), (false, NUM));
        desk.set(5, OFF);
        assert_eq!(desk.look(true), (false, NUM));
        assert_eq!(desk.look(true), (false, NUM));
        desk.set(4, CAPS);
        assert_eq!(desk.look(true), (true, BOTH), "a press after that counts");
    }

    #[test]
    fn a_keyboard_plugged_in_alone_sets_the_locks_once_its_leds_hold_still() {
        let mut desk = Desk::new(&[(4, NUM)]);
        unplug(desk.root.path(), 4);
        assert_eq!(desk.look(false), (false, NUM));
        plug(desk.root.path(), 5);
        assert_eq!(desk.look(false), (false, NUM));
        desk.set(5, CAPS);
        assert_eq!(desk.look(true), (false, NUM));
        assert_eq!(desk.look(true), (true, CAPS));
        desk.set(5, OFF);
        assert_eq!(desk.look(true), (true, OFF));
    }

    #[test]
    fn a_missing_led_is_not_an_led_that_is_off() {
        let mut desk = Desk::new(&[(4, NUM), (5, CAPS)]);
        std::fs::remove_dir_all(desk.root.path().join("input5::numlock")).unwrap();
        desk.keyboards = Keyboards::new(desk.keyboards.roots, &desk.state);
        assert_eq!(desk.locks(), BOTH);
        // The kernel removes a keyboard's LEDs one by one, and the device last.
        std::fs::remove_dir_all(desk.root.path().join("input4::numlock")).unwrap();
        assert_eq!(desk.look(false), (false, BOTH));
        desk.set(4, CAPS);
        assert_eq!(desk.look(false), (true, CAPS), "an LED that reads again is compared with its last state");
    }

    #[test]
    fn a_press_counts_while_devices_without_leds_come_and_go() {
        let mut desk = Desk::new(&[(4, OFF)]);
        add_input(desk.root.path(), 5, "17");
        assert_eq!(desk.look(false), (false, OFF));
        desk.set(4, CAPS);
        assert_eq!(desk.look(false), (true, CAPS), "a mouse was plugged in");
        std::fs::remove_dir_all(desk.root.path().join("input5")).unwrap();
        desk.set(4, OFF);
        assert_eq!(desk.look(false), (true, OFF), "and out");
    }

    #[test]
    fn looks_that_see_nothing_new_do_not_put_off_settling() {
        let mut desk = Desk::new(&[(4, OFF)]);
        plug(desk.root.path(), 5);
        desk.look(false);
        for _ in 0..5 {
            desk.now += POLL_INTERVAL / 5;
            desk.look(false);
        }
        desk.set(4, CAPS);
        assert_eq!(desk.look(false), (true, CAPS));
    }

    #[test]
    fn leds_going_off_before_their_keyboard_goes_change_no_lock() {
        let mut desk = Desk::new(&[(4, BOTH), (5, BOTH)]);
        let root = desk.root.path().to_path_buf();
        // One LED after the other: off, then gone.
        for (function, locks) in [("numlock", CAPS), ("capslock", [Some(false), None, Some(false)])] {
            desk.set(5, locks);
            assert!(!desk.keyboards.look(&desk.state, desk.now), "input5 {function} went off");
            desk.now += HOLD / 2;
            std::fs::remove_dir_all(root.join(format!("input5::{function}"))).unwrap();
            assert!(!desk.keyboards.look(&desk.state, desk.now), "input5 {function} is gone");
            desk.now += HOLD / 2;
        }
        assert_eq!(desk.look(true), (false, BOTH));
        assert_eq!(desk.look(true), (false, BOTH));
        desk.set(4, CAPS);
        assert_eq!(desk.look(true), (true, CAPS), "a press after that counts");
    }

    #[test]
    fn a_change_held_for_one_led_does_not_count_for_another() {
        let mut desk = Desk::new(&[(4, BOTH), (5, BOTH)]);
        desk.set(5, CAPS);
        assert!(!desk.keyboards.look(&desk.state, desk.now));
        desk.now += HOLD;
        std::fs::remove_dir_all(desk.root.path().join("input5::numlock")).unwrap();
        desk.set(5, [Some(false), None, Some(false)]);
        assert!(!desk.keyboards.look(&desk.state, desk.now), "Caps Lock went off just now");
        assert_eq!(desk.locks(), BOTH);
    }

    fn input_event(type_: u16, code: u16) -> [u8; INPUT_EVENT_SIZE] {
        let mut packet = [0u8; INPUT_EVENT_SIZE];
        packet[16..18].copy_from_slice(&type_.to_ne_bytes());
        packet[18..20].copy_from_slice(&code.to_ne_bytes());
        packet
    }

    #[test]
    fn led_events_and_dropped_ones_touch_the_leds() {
        assert!(touches_leds(&input_event(EV_LED, 1)));
        assert!(touches_leds(&input_event(EV_SYN, SYN_DROPPED)));
        assert!(!touches_leds(&input_event(EV_SYN, 0)));
        assert!(!touches_leds(&input_event(0x01, 0x3a)));
    }

    /// Runs [`follow`], with a FIFO as the event node of `input4` only.
    #[tokio::test(start_paused = true)]
    async fn led_events_skip_the_poll_and_everything_else_waits_for_it() {
        let desk = Desk::new(&[(4, OFF)]);
        let root = desk.root.path();
        std::fs::create_dir_all(root.join("input4::capslock/device/event4")).unwrap();
        nix::unistd::mkfifo(&root.join("event4"), nix::sys::stat::Mode::S_IRWXU).unwrap();
        let mut node = File::options().read(true).write(true).open(root.join("event4")).unwrap();
        let (events, mut published) = unbounded_channel();
        let (wake, woken) = unbounded_channel();

        let script = async {
            tokio::time::sleep(POLL_INTERVAL / 2).await;
            let start = tokio::time::Instant::now();
            set(root, 4, CAPS);
            io::Write::write_all(&mut node, &input_event(EV_LED, 1)).unwrap();
            published.recv().await.unwrap();
            assert!(start.elapsed() < POLL_INTERVAL / 4, "the event woke the look, and it held");

            set(root, 4, OFF);
            published.recv().await.unwrap();

            set(root, 4, NUM);
            published.recv().await.unwrap();
            plug(root, 25);
            wake.send(()).unwrap();
            io::Write::write_all(&mut node, &input_event(EV_LED, 0)).unwrap();
            tokio::time::sleep(POLL_INTERVAL * 4).await;
            assert!(published.try_recv().is_err(), "nobody pressed Num Lock");

            // Going, the kernel turns the LED off before it removes it.
            set(root, 25, NUM);
            tokio::time::sleep(POLL_INTERVAL * 2).await;
            set(root, 25, OFF);
            wake.send(()).unwrap();
            tokio::time::sleep(Duration::from_millis(25)).await;
            unplug(root, 25);
            tokio::time::sleep(POLL_INTERVAL * 4).await;
            assert!(published.try_recv().is_err(), "nobody pressed Num Lock");
        };
        tokio::select! {
            () = follow(desk.keyboards, &desk.state, &events, (wake.clone(), woken)) => panic!("it ended"),
            () = within(script) => {}
        }
        assert!(desk.state.lock().unwrap().num_lock);
    }
}
