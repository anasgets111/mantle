use std::time::Instant;

use super::MoveSpec;

#[derive(Debug, Clone)]
pub(crate) struct MoveTween {
    from: (f32, f32),
    pub(crate) offset: (f32, f32),
    pub(crate) started: Instant,
    spec: MoveSpec,
}

impl MoveTween {
    pub(crate) fn new(from: (f32, f32), spec: MoveSpec, now: Instant) -> Self {
        Self { from, offset: from, started: now, spec }
    }

    #[cfg(test)]
    pub(crate) fn test(offset: (f32, f32)) -> Self {
        use std::time::Duration;

        use super::Easing;

        Self::new(
            offset,
            MoveSpec { duration: Duration::from_millis(100), delay: Duration::ZERO, easing: Easing::Linear },
            Instant::now(),
        )
    }

    pub(crate) fn advance(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.started).saturating_sub(self.spec.delay);
        if elapsed >= self.spec.duration {
            return false;
        }
        let progress = self.spec.easing.apply(elapsed.as_secs_f32() / self.spec.duration.as_secs_f32());
        self.offset = (self.from.0 * (1.0 - progress), self.from.1 * (1.0 - progress));
        true
    }

    pub(crate) fn holds_until(&self, now: Instant) -> Option<Instant> {
        if self.spec.duration.is_zero() {
            return None;
        }
        let lead = self.spec.delay.saturating_sub(now.saturating_duration_since(self.started));
        (!lead.is_zero()).then_some(self.started + self.spec.delay)
    }
}
