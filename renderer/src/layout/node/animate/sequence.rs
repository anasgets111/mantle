use std::rc::Rc;
use std::time::Duration;

use mlua::Value;

use super::Animatable;
use super::easing::Easing;
use super::spring::{Spring, SpringConstants};
use crate::layout::node::{LayoutError, invalid, preview_for_error};
use crate::lua::luacats::lua_shape;
use crate::lua::marshal::out_of_range;

// The first frame anchors the sequence; only later frames contribute to its duration.
lua_shape! {
    /// A bare value, or a frame with its own timing. `duration = 0` jumps; repeating the previous
    /// value holds. `spring` replaces `easing` for this segment.
    #[alias = "Keyframe"]
    #[derive(Debug, Clone, PartialEq)]
    pub struct KeyframeInput {
        pub value: Value as Animatable,
        pub duration: Option<Duration>,
        pub easing: Option<Easing>,
        pub spring: Option<SpringConstants>,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Keyframe {
    pub value: Animatable,
    pub duration: Duration,
    pub curve: Curve,
}

/// How one segment travels from its start frame to its end frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Curve {
    Eased(Easing),
    /// A spring from rest; the segment's end cuts the tail (ADR-0154 amendment).
    Spring(Spring),
}

impl Curve {
    fn progress(&self, into: Duration, length: Duration) -> f32 {
        match self {
            Self::Eased(easing) => easing.apply(into.as_secs_f32() / length.as_secs_f32()),
            Self::Spring(spring) => spring.at(into),
        }
    }
}

/// A property walking a list of values, some number of times (ADR-0152).
#[derive(Debug, Clone, PartialEq)]
pub struct Sequence {
    /// At least two: the value it starts on, then one per segment. Shared rather than owned
    /// because the retained tree is cloned whole every frame and this list never changes after it
    /// is parsed -- a reference count moves instead of every keyframe in every running sequence.
    pub frames: Rc<[Keyframe]>,
    /// `None` is `Animation.Infinite`: it repeats for as long as the entry is there.
    pub loops: Option<u32>,
    /// One time through, which is every segment but the first frame's. Summed once here because
    /// both `at` and `done` want it on every tick of every running sequence, and the frames it
    /// sums are fixed when the entry is parsed.
    cycle: Duration,
    /// The first frame was `"current"`: [`Self::starting_at`] fills in the value on screen when the
    /// run starts. Until then `frames[0]` stands in with the second frame's value, which keeps the
    /// frame list uniform; a run with no value to start from never begins, so it is never played.
    pub live_start: bool,
    /// The entry's `run`: a different value is a different run, whatever the frames.
    pub run: Option<f32>,
}

impl Sequence {
    /// `None` when one time through would take no time, which is a list that is all jumps. Endless
    /// it would ask the compositor for a frame forever while showing one still value; counted it
    /// is a snap, which a config writes by leaving `animate` off the property (ADR-0152).
    fn new(frames: Vec<Keyframe>, loops: Option<u32>) -> Option<Self> {
        let cycle: Duration = frames.iter().skip(1).map(|frame| frame.duration).sum();
        (!cycle.is_zero()).then_some(Self { frames: frames.into(), loops, cycle, live_start: false, run: None })
    }

    /// The value `elapsed` into the run: the segment holding that instant, eased. A segment of no
    /// duration is a jump rather than a stop, so it is stepped over and its value shows only as
    /// the start of whatever follows.
    pub(super) fn at(&self, elapsed: Duration, property: &str) -> Animatable {
        let last = || self.frames.last().expect("a parsed sequence has frames").value.clone();
        if self.done(elapsed) {
            return last();
        }
        // The phase and the walk across segments stay in whole nanoseconds, and only the chosen
        // segment's fraction of itself becomes a float. An endless sequence runs for the life of
        // the process, and an `f32`'s 24-bit mantissa loses a millisecond of resolution after
        // about two hours of elapsed time and a whole 100 ms cycle after a fortnight, at which
        // point the phase stops advancing and the animation freezes and jumps. Subtracting the
        // segments in floats has the smaller version of the same fault: `0.4 - 0.3 < 0.1` holds in
        // `f32`, so an instant landing exactly on a boundary reads as just short of it and a jump
        // scheduled there waits for the next frame.
        let mut at = Duration::from_nanos((elapsed.as_nanos() % self.cycle.as_nanos()) as u64);
        for pair in self.frames.windows(2) {
            let (start, end) = (&pair[0], &pair[1]);
            if at < end.duration {
                let progress = end.curve.progress(at, end.duration);
                return start.value.lerp(&end.value, progress, property);
            }
            at -= end.duration;
        }
        last()
    }

    /// How much longer the segment `elapsed` into the run sits on one value, when it ends where it began.
    pub(super) fn hold_left(&self, elapsed: Duration) -> Option<Duration> {
        let mut at = Duration::from_nanos((elapsed.as_nanos() % self.cycle.as_nanos()) as u64);
        for pair in self.frames.windows(2) {
            if at < pair[1].duration {
                return (pair[0].value == pair[1].value).then(|| pair[1].duration - at);
            }
            at -= pair[1].duration;
        }
        None
    }

    /// Whether `fresh`, parsed from this pass's entry, is the run `self` already started: the same
    /// frames, `loops` and `run`. A live first frame matches whatever value it started on.
    pub(super) fn same_run(&self, fresh: &Self) -> bool {
        let head = fresh.live_start || self.frames[0] == fresh.frames[0];
        head && self.live_start == fresh.live_start
            && self.loops == fresh.loops
            && self.run == fresh.run
            && self.frames[1..] == fresh.frames[1..]
    }

    /// This sequence with its first frame set to `shown`, the value on screen as the run starts.
    pub(super) fn starting_at(&self, shown: Animatable) -> Self {
        let mut frames = self.frames.to_vec();
        frames[0].value = shown;
        Self { frames: frames.into(), ..self.clone() }
    }

    /// How long a finite run takes; zero for an infinite one.
    pub(super) fn played(&self) -> Duration {
        self.cycle * self.loops.unwrap_or(0)
    }

    /// Whether a run that started `elapsed` ago has played out. An infinite one never has.
    pub(super) fn done(&self, elapsed: Duration) -> bool {
        self.loops.is_some_and(|loops| elapsed >= self.cycle * loops)
    }
}

const INFINITE: &str = "infinite";
const CURRENT: &str = "current";

#[derive(Debug, Clone, Copy)]
pub(super) enum Loops {
    Count(u32),
    Infinite,
}
crate::lua::luacats::spelled!(Loops => format!("{}|\"{INFINITE}\"", u32::lua()));

impl crate::layout::node::input::Input for Loops {
    fn from_value(property: &str, key: &str, value: &Value) -> Result<Option<Self>, LayoutError> {
        if matches!(value, Value::String(name) if name.to_str().is_ok_and(|name| name == INFINITE)) {
            return Ok(Some(Self::Infinite));
        }
        Ok(u32::from_value(property, key, value)?.map(Self::Count))
    }
}

/// An entry's `keyframes` and `loops`, if it has them. A frame is a bare value, or a table naming
/// its own `duration` and `easing` or `spring` in place of the entry's; the first frame is where
/// the property starts and the timing on it is never read. `loops` is a count or `"infinite"`, one
/// by default.
pub(super) fn parse_sequence(
    property: &str,
    field: &str,
    keyframes: &Value,
    duration: Duration,
    curve: Curve,
    loops: Option<Loops>,
) -> Result<Option<Sequence>, LayoutError> {
    let Value::Table(keyframes) = keyframes else {
        return match keyframes {
            Value::Nil => Ok(None),
            other => Err(invalid(field, format!("`keyframes` is a list of values, got {}", preview_for_error(other)))),
        };
    };
    let mut frames = Vec::new();
    let mut live_start = false;
    for (index, frame) in keyframes.sequence_values::<Value>().enumerate() {
        let frame = frame.map_err(|e| invalid(field, e.to_string()))?;
        let at = format!("{field}.keyframes[{}]", index + 1);
        // Only the bare string on the first frame: it has no value to parse until the run starts.
        if index == 0 && matches!(&frame, Value::String(word) if word.to_str().is_ok_and(|word| word == CURRENT)) {
            live_start = true;
            frames.push(Keyframe { value: Animatable::Number(0.0), duration, curve });
            continue;
        }
        let (value, duration, curve) = match frame {
            // A frame that names nothing of its own is still a table when the value is one, so an
            // explicit `value` key is what tells the two apart.
            Value::Table(table) if table.contains_key("value").unwrap_or(false) => {
                let frame = KeyframeInput::read(&at, &table)?;
                let curve = match (frame.easing, frame.spring) {
                    (Some(_), Some(_)) => {
                        return Err(invalid(&at, "`easing` and `spring` are two curves for one segment; name one"));
                    }
                    (Some(easing), None) => Curve::Eased(easing),
                    (None, Some(constants)) => Curve::Spring(constants.into_spring(&at)?),
                    (None, None) => curve,
                };
                (frame.value, frame.duration.unwrap_or(duration), curve)
            }
            plain => (plain, duration, curve),
        };
        let value = Animatable::from_value(property, Some(&value))?.ok_or_else(|| {
            invalid(&at, format!("must be a value a tween can carry, got {}", preview_for_error(&value)))
        })?;
        frames.push(Keyframe { value, duration, curve });
    }
    if frames.len() < 2 {
        return Err(invalid(field, format!("`keyframes` needs at least two values, got {}", frames.len())));
    }
    // A list is read from index 1 until the first hole, so `{ [1] = 0, [2] = 1, [4] = 0 }` would
    // quietly become two frames. Count what the table actually holds and refuse the mismatch: a
    // config that miscounted its own loop should fail the pass, like every other typo here.
    let mut entries = 0usize;
    for pair in keyframes.pairs::<Value, Value>() {
        pair.map_err(|e| invalid(field, e.to_string()))?;
        entries += 1;
    }
    if entries != frames.len() {
        return Err(invalid(
            field,
            format!("`keyframes` is a list; it holds {entries} entries but only {} run from index 1", frames.len()),
        ));
    }
    if live_start {
        frames[0].value = frames[1].value.clone();
    }
    let loops = match loops.unwrap_or(Loops::Count(1)) {
        Loops::Infinite => None,
        Loops::Count(count) if (1..=10_000).contains(&count) => Some(count),
        Loops::Count(count) => {
            return Err(invalid(field, format!("`loops` {}", out_of_range(1, 10_000, format!("integer {count}")))));
        }
    };
    Sequence::new(frames, loops).map(|sequence| Some(Sequence { live_start, ..sequence })).ok_or_else(|| {
        invalid(field, "every `keyframes` segment lasts no time: a sequence that takes none is a jump".to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::node::animate::*;
    use crate::layout::node::rect_props;

    impl AnimationSpec {
        fn sequence(&self) -> Option<Sequence> {
            match &self.motion {
                Motion::Sequence(sequence) => Some(sequence.clone()),
                _ => None,
            }
        }
    }

    /// ADR-0152: a bare value takes the entry's timing, a table names its own, and the first
    /// frame is only a starting point -- nothing eases into it, so its timing is never read.
    #[test]
    fn a_keyframe_list_takes_the_entrys_timing_unless_a_frame_names_its_own() {
        let lua = Lua::new();
        let spec = parse_animate(
            "rect",
            &rect_props(
                &lua,
                r#"return { animate = { opacity = { duration = 200, easing = "linear", loops = "infinite",
                    keyframes = { 1, 0.4, { value = 1, duration = 50, easing = "out_cubic" } } } } }"#,
            ),
        )
        .unwrap()
        .0
        .remove("opacity")
        .expect("opacity has a spec");
        let sequence = spec.sequence().expect("the entry named keyframes");
        assert_eq!(sequence.loops, None, "\"infinite\" is no count at all");
        assert_eq!(sequence.frames.len(), 3);
        assert_eq!(sequence.frames[1].duration, Duration::from_millis(200), "the entry's duration");
        assert_eq!(sequence.frames[2].duration, Duration::from_millis(50), "its own");
        assert_eq!(sequence.frames[2].curve, Curve::Eased(Easing::OutCubic));
        assert_eq!(sequence.cycle, Duration::from_millis(250), "the first frame's timing is not in it");
    }

    /// The walk itself: each segment eases between its own two frames, an exhausted run holds the
    /// last one, and an endless run wraps rather than stopping.
    #[test]
    fn a_sequence_walks_its_frames_and_wraps_only_when_it_loops() {
        let lua = Lua::new();
        let sequence = |src: &str| {
            parse_animate("rect", &rect_props(&lua, src)).unwrap().0.remove("opacity").unwrap().sequence().unwrap()
        };
        // Compared with a tolerance: the wrap is an `f32` remainder, so 250 ms into a 200 ms cycle
        // lands a hair under 50 rather than on it.
        let at = |sequence: &Sequence, millis: u64| {
            let Animatable::Number(value) = sequence.at(Duration::from_millis(millis), "opacity") else {
                panic!("an opacity sequence carries numbers")
            };
            value
        };

        let once = sequence(
            r#"return { animate = { opacity = { duration = 100, easing = "linear", keyframes = { 0, 1, 0 } } } }"#,
        );
        for (millis, want, why) in [
            (0, 0.0, "the first frame"),
            (50, 0.5, "halfway up"),
            (100, 1.0, "the first segment's end is the second's start"),
            (150, 0.5, "halfway back down"),
            (200, 0.0, "played out, holding the last frame"),
            (5_000, 0.0, "and holding it however long after"),
        ] {
            assert!((at(&once, millis) - want).abs() < 1e-5, "{why}: got {}", at(&once, millis));
        }
        assert!(once.done(Duration::from_millis(200)) && !once.done(Duration::from_millis(199)));

        let endless = sequence(
            r#"return { animate = { opacity = { duration = 100, easing = "linear", loops = "infinite",
                keyframes = { 0, 1, 0 } } } }"#,
        );
        assert!((at(&endless, 250) - 0.5).abs() < 1e-5, "back round the first segment: got {}", at(&endless, 250));
        assert!(!endless.done(Duration::from_secs(3_600)));
    }

    /// An endless sequence runs as long as the shell does, so the phase has to come from whole
    /// nanoseconds rather than seconds in an `f32`, whose mantissa is out of milliseconds after a
    /// couple of hours and out of whole cycles after a fortnight.
    #[test]
    fn an_endless_sequence_keeps_its_phase_after_a_fortnight() {
        let lua = Lua::new();
        let sequence = parse_animate(
            "rect",
            &rect_props(
                &lua,
                r#"return { animate = { opacity = { duration = 100, easing = "linear", loops = "infinite",
                    keyframes = { 0, 1 } } } }"#,
            ),
        )
        .unwrap()
        .0
        .remove("opacity")
        .unwrap()
        .sequence()
        .unwrap();
        let at = |elapsed: Duration| match sequence.at(elapsed, "opacity") {
            Animatable::Number(value) => value,
            other => panic!("an opacity sequence carries numbers, got {other:?}"),
        };
        let fortnight = Duration::from_secs(14 * 24 * 60 * 60);
        for (offset, want) in [(0, 0.0), (25, 0.25), (50, 0.5), (75, 0.75)] {
            let elapsed = fortnight + Duration::from_millis(offset);
            assert!((at(elapsed) - want).abs() < 1e-5, "a fortnight and {offset} ms in: got {}", at(elapsed));
        }
        assert!(at(fortnight) != at(fortnight + Duration::from_millis(1)), "and it still moves per millisecond");
    }

    /// A delay offsets a sequence's whole run once, not each time round: the phase is measured
    /// from the moment the first frame is left, so an endless loop keeps its cycle.
    #[test]
    fn a_delay_offsets_a_sequence_once_rather_than_every_cycle() {
        let lua = Lua::new();
        let specs = parse_animate(
            "rect",
            &rect_props(&lua, "return { animate = { opacity = { duration = 100, delay = 40, keyframes = { 0, 1 }, loops = \"infinite\" } } }"),
        )
        .unwrap().0;
        let started = Instant::now();
        let tween =
            Tween::new("opacity", Animatable::Number(0.0), Animatable::Number(1.0), started, specs["opacity"].clone());
        let at = |ms| match tween.at(started + Duration::from_millis(ms)) {
            Animatable::Number(n) => n,
            other => panic!("{other:?}"),
        };
        assert!(at(0) < 1e-6 && at(40) < 1e-6, "held on the first frame through the delay");
        assert!((at(90) - 0.5).abs() < 1e-3, "half a cycle in, 40 ms late");
        assert!((at(190) - 0.5).abs() < 1e-3, "and half of the next one, still 40 ms late");
    }

    fn number(value: Animatable) -> f32 {
        let Animatable::Number(value) = value else { panic!("a number property carries numbers, got {value:?}") };
        value
    }

    fn sequence_of(property: &str, entry: &str) -> Sequence {
        let lua = Lua::new();
        let source = format!("return {{ animate = {{ {property} = {entry} }} }}");
        let spec = parse_animate("rect", &rect_props(&lua, &source)).unwrap().0.remove(property).unwrap();
        spec.sequence().unwrap()
    }

    /// A spring segment rings past its end frame in real seconds, lands exactly on it once settled,
    /// and a step shorter than the settle cuts the tail at the frame boundary. The phase is still
    /// whole nanoseconds, so an endless loop repeats bit for bit.
    #[test]
    fn a_spring_segment_overshoots_lands_on_its_frame_and_loops_without_drift() {
        let sequence = sequence_of(
            "width",
            r#"{ duration = 1000, loops = "infinite", spring = { stiffness = 400, damping = 20 },
                keyframes = { 0, 100, { value = 0, duration = 100 } } }"#,
        );
        let at = |millis: u64| number(sequence.at(Duration::from_millis(millis), "width"));
        let peak = (0..1000).step_by(5).map(at).fold(f32::MIN, f32::max);
        assert!(peak > 110.0, "rings past the frame it heads for: peak {peak}");
        assert_eq!(at(999), 100.0, "settled before the step ends, pinned on the frame");
        assert_eq!(at(1000), 100.0, "the next segment starts on it");
        assert!(at(1099) > 0.5, "a 100 ms step cuts the spring's tail short: {}", at(1099));
        assert_eq!(at(1100), 0.0, "and the boundary lands on the frame regardless");
        let cycle = 1100u64;
        for millis in (0..cycle).step_by(7) {
            for laps in [1, 1_000, 1_100_000] {
                assert_eq!(at(millis), at(millis + laps * cycle), "{millis} ms, {laps} laps on");
            }
        }
    }
}
