use super::{Duration, Instant, TimeModel};

/// A time model where time advances by a constant amount at each scheduling point, and jumps to the next deadline when
/// no task can run.
#[derive(Clone, Debug)]
pub struct ConstantSteppedTimeModel {
    step_size: Duration,
}

impl ConstantSteppedTimeModel {
    /// Create a ConstantSteppedTimeModel
    pub fn new(step_size: Duration) -> Self {
        Self { step_size }
    }
}

impl TimeModel for ConstantSteppedTimeModel {
    fn step(&mut self, now: Instant, _next_deadline: Option<Instant>) -> Instant {
        now.saturating_add(self.step_size)
    }
}
