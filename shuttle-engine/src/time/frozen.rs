use super::TimeModel;

/// A time model where time does not advance unless forced: the clock only moves on `shuttle::time::advance`, or to the
/// next timer's deadline when no task can run. A sleeping thread or future can't run until then, so this model is
/// like tokio's paused clock, and a task that waits for a sleeper by spinning never sees it wake up. Shuttle's default
/// time model differs in `thread::sleep`, which there is a scheduling point after which the thread can run again.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct FrozenTimeModel;

impl FrozenTimeModel {
    /// Create a new Frozen time model
    pub fn new() -> Self {
        Self
    }
}

impl TimeModel for FrozenTimeModel {
    fn clock_moves_at_scheduling_points(&self) -> bool {
        false
    }
}
