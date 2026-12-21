//! The interface between Shuttle and a time model.
//!
//! This interface is unstable: it may change in any release, while we work out how time models fit with other parts of
//! Shuttle (e.g., one clock per runtime). It is public only with the `unstable-time-models` feature.

use super::Instant;

/// How the clock of an execution moves.
///
/// Shuttle owns the clock, and the timers that tasks register. A time model only decides where the clock goes at a
/// scheduling point ([`TimeModel::step`]) and when no task can run ([`TimeModel::advance_when_idle`]). The clock also
/// moves on `shuttle::time::advance`, whatever the model. Shuttle never moves the clock backwards, and wakes the
/// timers whose deadlines the clock reaches.
///
/// Shuttle calls a model outside its own state, so a model can call into Shuttle (e.g., to draw a random number from
/// the scheduler, so that a failing execution replays with the same clock).
pub trait TimeModel: std::fmt::Debug {
    /// Prepares the model for the next execution. The clock starts at the same instant in every execution.
    fn new_execution(&mut self) {}

    /// Where the clock goes at a scheduling point, given the current time `now` and the earliest deadline of the
    /// registered timers, if there is one. A result before `now` leaves the clock where it is.
    ///
    /// By default, the clock doesn't move.
    fn step(&mut self, now: Instant, next_deadline: Option<Instant>) -> Instant {
        let _ = next_deadline;
        now
    }

    /// Where the clock goes when no task can run, given the current time `now` and the earliest deadline of the
    /// registered timers. Shuttle moves the clock to the result, or to `next_deadline` if that is later. If the result
    /// is `None`, the clock stays where it is, and the execution ends as a deadlock if no task can run.
    ///
    /// By default, the clock jumps to `next_deadline`.
    fn advance_when_idle(&mut self, now: Instant, next_deadline: Instant) -> Option<Instant> {
        let _ = now;
        Some(next_deadline)
    }

    /// Whether [`TimeModel::step`] can move the clock. If not, Shuttle doesn't call it, which saves its cost at every
    /// scheduling point. Shuttle asks once per execution.
    ///
    /// By default, `true`.
    fn clock_moves_at_scheduling_points(&self) -> bool {
        true
    }

    /// Whether `thread::sleep` is a single scheduling point, after which Shuttle moves the clock forward to the sleep's
    /// deadline, rather than blocking the thread until the clock reaches the deadline. Shuttle asks once per execution.
    ///
    /// By default, `false`. Shuttle's default time model returns `true`, which is how `thread::sleep` behaved before
    /// Shuttle modelled time.
    fn thread_sleep_is_a_yield(&self) -> bool {
        false
    }
}
