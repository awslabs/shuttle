//! The interface between Shuttle and a time model.

use super::Instant;

/// How the clock of an execution moves.
///
/// Shuttle owns the clock, and the timers that tasks register. A time model only decides where the clock goes when no
/// task can run ([`TimeModel::advance_when_idle`]). The clock also moves on `shuttle::time::advance` and
/// `thread::sleep`, whatever the model. Shuttle never moves the clock backwards, and wakes the timers whose deadlines
/// the clock reaches.
///
/// Shuttle calls a model outside its own state, so a model can call into Shuttle (e.g., to draw a random number from
/// the scheduler, so that a failing execution replays with the same clock).
pub(crate) trait TimeModel: std::fmt::Debug {
    /// Where the clock goes when no task can run, given the current time `now` and the earliest deadline of the
    /// registered timers. Shuttle moves the clock to the result, or to `next_deadline` if that is later. If the result
    /// is `None`, the clock stays where it is, and the execution ends as a deadlock if no task can run.
    ///
    /// By default, the clock jumps to `next_deadline`.
    fn advance_when_idle(&mut self, now: Instant, next_deadline: Instant) -> Option<Instant> {
        let _ = now;
        Some(next_deadline)
    }
}
