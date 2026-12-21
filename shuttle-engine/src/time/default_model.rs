use super::TimeModel;

/// The time model of [`Runner::new`](crate::Runner::new), which keeps how Shuttle behaved before it modelled time: the
/// clock doesn't move at scheduling points, and the timers of async sleeps, timeouts and intervals fire when the clock
/// reaches them or when no task can run (see [`crate::time`]).
///
/// Clients can't name this type, so that it can change, or be renamed, later.
#[derive(Debug, Default)]
pub(crate) struct DefaultTimeModel;

impl TimeModel for DefaultTimeModel {}
