use super::TimeModel;

/// The time model of [`Runner::new`](crate::Runner::new), which keeps how Shuttle behaved before it modelled time.
/// `thread::sleep` is a single scheduling point, after which the sleeping thread can run again right away, so tests
/// explore the same schedules whatever they sleep for; when the thread continues, the clock moves forward to the
/// deadline of its sleep. The clock doesn't move at scheduling points, and the timers of async sleeps, timeouts and
/// intervals fire when the clock reaches them or when no task can run.
///
/// Clients can't name this type, so that it can change, or be renamed, later.
#[derive(Debug, Default)]
pub(crate) struct DefaultTimeModel;

impl TimeModel for DefaultTimeModel {
    fn clock_moves_at_scheduling_points(&self) -> bool {
        false
    }

    fn thread_sleep_is_a_yield(&self) -> bool {
        true
    }
}
