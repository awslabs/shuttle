//! The clock and the timers of an execution.

use std::collections::{BTreeMap, HashMap};
use std::{cell::RefCell, rc::Rc, sync::Arc, task::Waker};

use super::{Instant, TimeModel, SIMULATED_EPOCH};
use crate::runtime::execution::ExecutionState;

// Timers are ordered by deadline, and then by id, which is creation order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct TimerKey {
    deadline: Instant,
    id: u64,
}

/// The clock of an execution and the timers that its tasks have registered. Shuttle owns both. The time model only
/// decides where the clock moves (see [`TimeModel`]).
#[derive(Debug)]
pub(crate) struct Clock {
    model: Rc<RefCell<dyn TimeModel>>,
    // What the model said about itself at the start of the execution (see `TimeModel`).
    moves_at_scheduling_points: bool,
    thread_sleep_is_a_yield: bool,
    now: Instant,
    timers: BTreeMap<TimerKey, Waker>,
    // The deadline of each registered timer, so that resetting or cancelling a timer also removes its old entry.
    deadlines: HashMap<u64, Instant>,
    next_timer_id: u64,
    // Timers can outlive an execution, but their ids must not refer to timers in a later one.
    execution: Arc<()>,
    // Set while the scheduler wakes expired timers, when no task is running (see `FiringTimers`).
    firing: bool,
}

impl Clock {
    pub(crate) fn new(model: Rc<RefCell<dyn TimeModel>>) -> Self {
        let (moves_at_scheduling_points, thread_sleep_is_a_yield) = {
            let model = model.borrow();
            (
                model.clock_moves_at_scheduling_points(),
                model.thread_sleep_is_a_yield(),
            )
        };
        Self {
            model,
            moves_at_scheduling_points,
            thread_sleep_is_a_yield,
            now: Instant(SIMULATED_EPOCH),
            timers: BTreeMap::new(),
            deadlines: HashMap::new(),
            next_timer_id: 0,
            execution: Arc::new(()),
            firing: false,
        }
    }

    pub(crate) fn now(&self) -> Instant {
        self.now
    }

    /// Whether `thread::sleep` is a single scheduling point (see [`TimeModel::thread_sleep_is_a_yield`]).
    pub(crate) fn thread_sleep_is_a_yield(&self) -> bool {
        self.thread_sleep_is_a_yield
    }

    /// Whether the scheduler is waking timers, when no task is running.
    pub(crate) fn firing(&self) -> bool {
        self.firing
    }

    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.timers.first_key_value().map(|(key, _)| key.deadline)
    }

    /// A new timer id, and a token for the execution that the timer belongs to.
    pub(crate) fn new_timer(&mut self) -> (u64, Arc<()>) {
        self.next_timer_id += 1;
        (self.next_timer_id, Arc::clone(&self.execution))
    }

    /// Whether a timer that was created with `execution` belongs to this execution.
    pub(crate) fn owns(&self, execution: &Arc<()>) -> bool {
        Arc::ptr_eq(&self.execution, execution)
    }

    /// Registers timer `id` with `deadline` and `waker`, replacing any earlier registration of `id`, and returns
    /// whether it is registered (it isn't if `deadline` has passed), with the waker that it replaced. The caller drops
    /// that waker after releasing the execution state, as dropping it may run user code.
    pub(crate) fn register(&mut self, id: u64, deadline: Instant, waker: Waker) -> (bool, Option<Waker>) {
        let previous = self.unregister(id);
        if deadline <= self.now {
            return (false, previous);
        }
        self.deadlines.insert(id, deadline);
        self.timers.insert(TimerKey { deadline, id }, waker);
        (true, previous)
    }

    /// Removes timer `id`, if it is registered, and returns its waker (see [`Clock::register`]).
    pub(crate) fn unregister(&mut self, id: u64) -> Option<Waker> {
        let deadline = self.deadlines.remove(&id)?;
        self.timers.remove(&TimerKey { deadline, id })
    }

    /// Moves the clock forward to `to`, unless it is there already, and returns the wakers of the timers that expire,
    /// in deadline order. The caller wakes them after releasing the execution state, as a waker may call back into
    /// Shuttle.
    fn move_to(&mut self, to: Instant) -> Vec<Waker> {
        self.now = self.now.max(to);
        let mut expired = Vec::new();
        while let Some(entry) = self.timers.first_entry() {
            if entry.key().deadline > self.now {
                break;
            }
            let (key, waker) = entry.remove_entry();
            self.deadlines.remove(&key.id);
            expired.push(waker);
        }
        expired
    }
}

/// Moves the clock of the current execution to the instant that `to` returns, unless it is there already, and wakes
/// the timers that expire. `to` runs while the execution state is borrowed, and the wakers after.
pub(crate) fn move_clock(to: impl FnOnce(&Clock) -> Instant) {
    let expired = ExecutionState::with(|state| {
        let to = to(&state.clock);
        state.clock.move_to(to)
    });
    for waker in expired {
        waker.wake();
    }
}

/// At a scheduling point, moves the clock where the time model says, and wakes the timers that expire. Does nothing if
/// the model's clock doesn't move at scheduling points, and while no task is running: during cleanup, and while the
/// scheduler wakes timers (whose wakers may reach a scheduling point).
pub(crate) fn step_clock() {
    let Some((model, now, next_deadline)) = ExecutionState::with(|state| {
        let clock = &state.clock;
        if !clock.moves_at_scheduling_points || clock.firing || state.in_cleanup() {
            return None;
        }
        Some((Rc::clone(&clock.model), clock.now, clock.next_deadline()))
    }) else {
        return;
    };
    // The model runs outside the execution state's borrow, so that it can call into Shuttle (e.g., to draw a random
    // number).
    let to = model.borrow_mut().step(now, next_deadline);
    if to > now {
        move_clock(|_| to);
    }
}

/// Before the scheduler runs, while no task is runnable, moves the clock to the next deadline, or later if the time
/// model says so, and wakes the timers that expire there. Stops once a task is runnable, when no timer is left, or
/// when the time model leaves the clock where it is. Does nothing if the scheduler has already decided (in
/// `ExecutionState::maybe_yield`). A timer doesn't always make a task runnable, since its waker may belong to a custom
/// executor.
///
/// No task is running here, so scheduling points are no-ops while the wakers run (see `FiringTimers`).
pub(crate) fn wake_sleepers_until_runnable() {
    loop {
        let Some((model, now, next_deadline)) = ExecutionState::with(|state| {
            let next_deadline = state.clock.next_deadline()?;
            if state.has_scheduled() || state.any_runnable() {
                return None;
            }
            Some((Rc::clone(&state.clock.model), state.clock.now, next_deadline))
        }) else {
            return;
        };
        let Some(to) = model.borrow_mut().advance_when_idle(now, next_deadline) else {
            return;
        };
        let to = to.max(next_deadline);
        let _firing = FiringTimers::start();
        move_clock(|_| to);
    }
}

/// Marks the scheduler as waking timers for as long as it lives. A waker can do anything, such as unparking a thread
/// or notifying a condition variable, and those operations have scheduling points. With no task running, the
/// scheduling points must not try to switch away from one.
struct FiringTimers;

impl FiringTimers {
    fn start() -> Self {
        ExecutionState::with(|state| state.clock.firing = true);
        Self
    }
}

impl Drop for FiringTimers {
    fn drop(&mut self) {
        ExecutionState::with(|state| state.clock.firing = false);
    }
}
