//! Shuttle Time Modeling
//!
//! Timing primitives allow Shuttle tests to interact with wall-clock time (Instant, Duration, sleep, etc.) in a deterministic manner
//!
//! How time passes depends on the [`TimeModel`] of the test. Under the default one, which [`Runner::new`](crate::Runner::new)
//! and the `check_*` functions use, `thread::sleep` is a single scheduling point, as before Shuttle modelled time, and
//! moves the clock forward to the sleep's deadline once the thread continues. [`frozen::FrozenTimeModel`] and
//! [`constant_stepped::ConstantSteppedTimeModel`] and [`randomly_stepped::RandomlySteppedTimeModel`] can be chosen with
//! `Runner::new_with_time_model`.

use std::cmp::Ordering;
use std::future::Future;
use std::ops::{Add, AddAssign, Sub, SubAssign};

use std::{cell::RefCell, rc::Rc, sync::Arc};

use std::pin::Pin;

use std::task::{Context, Poll, Waker};

use crate::config::ShuttleConfig;
use crate::runtime::execution::ExecutionState;

use crate::runtime::thread;

/// Constant stepped time model implementation
pub mod constant_stepped;
mod default_model;
/// Frozen time model implementation
pub mod frozen;
/// Randomly stepped time model implementation
pub mod randomly_stepped;

/// The trait implemented by each TimeModel
///
/// A model owns the clock and the registered timers, but never calls a timer's waker itself: Shuttle
/// collects the expired ones with [`TimeModel::take_expired`] after every clock change, and wakes them
/// once it has released its borrow of the model, because a waker may call back into Shuttle.
pub trait TimeModel: std::fmt::Debug {
    /// Moves the clock forward to the earliest registered deadline, if that is later than the current
    /// time. Returns false if no timer is registered. Called when no task is runnable, so that tasks
    /// waiting on a timer can make progress.
    fn advance_to_next_deadline(&mut self) -> bool;

    /// Reset the TimeModel state for the next Shuttle iteration
    fn new_execution(&mut self);

    /// Callback after each scheduling step to allow the TimeModel to update itself
    fn step(&mut self);

    /// Whether [`TimeModel::step`] does anything. Shuttle asks once per execution, after
    /// [`TimeModel::new_execution`], and doesn't call `step` during that execution if the answer is no,
    /// which saves work at every scheduling point. Defaults to yes.
    ///
    /// This is not part of the public API, and may change or go away.
    #[doc(hidden)]
    fn needs_step(&self) -> bool {
        true
    }

    /// Used to create the TimeModel's Instant struct in functions like Instant::now()
    fn instant(&self) -> Instant;

    /// Pauses the clock, as tokio's `time::pause` does: until [`TimeModel::resume`], the clock no longer moves at
    /// scheduling points, but still moves on [`TimeModel::advance`] and to the next deadline when no task can run.
    /// Called by [`pause`]. A model whose clock doesn't move at scheduling points can ignore it.
    fn pause(&mut self);

    /// Undoes [`TimeModel::pause`]. Called by [`resume`].
    fn resume(&mut self);

    /// Manually advances the TimeModel's clock by a fixed amount
    fn advance(&mut self, duration: Duration);

    /// Callback for registering a sleep/timeout on the current task. It is up to the TimeModel
    /// implementation to determine when to wake the sleeping task.
    ///
    /// Returns `Poll::Pending` if the waker was registered, or `Poll::Ready(())` if the deadline has
    /// already elapsed, in which case the waker is not kept.
    ///
    /// Re-registering an id replaces its deadline and waker. If the deadline has elapsed, any
    /// existing registration for that id must be removed before returning `Poll::Ready(())`.
    fn register_sleep(&mut self, deadline: Instant, id: u64, waker: Waker) -> Poll<()>;

    /// Removes a timer and releases its waker, if it is registered.
    ///
    /// This is also called when timers are dropped during execution cleanup, so implementations
    /// must not require a current task. Removing an id that is no longer registered is a no-op.
    fn unregister_sleep(&mut self, id: u64);

    /// Removes every timer whose deadline is at or before the current time, and returns their wakers
    /// in the order they should be woken.
    fn take_expired(&mut self) -> Vec<Waker>;

    /// Whether `thread::sleep` is only a scheduling point, after which Shuttle moves the clock forward to the sleep's
    /// deadline, rather than blocking the thread until the deadline, as it does by default. Shuttle's default time model
    /// uses this to keep how `thread::sleep` behaved before time models.
    ///
    /// This is not part of the public API, and may change or go away.
    #[doc(hidden)]
    fn sleep_is_a_scheduling_point(&self) -> bool {
        false
    }
    /// Build this time model from the global configuration, as
    /// [`Scheduler::build`](crate::scheduler::Scheduler::build) builds a scheduler. Settings that no field
    /// of `ShuttleConfig` covers can be read with [`ShuttleConfig::time_model_arg`].
    ///
    /// # Panics
    ///
    /// The default implementation panics, for time models that can't be built from a configuration.
    fn build(_config: &ShuttleConfig) -> Self
    where
        Self: Sized,
    {
        panic!("{} can't be built from a ShuttleConfig", std::any::type_name::<Self>())
    }
}

pub(crate) use default_model::DefaultTimeModel;

/// Provides a reference to the current TimeModel for this execution.
/// Uses `Rc::clone` so that ExecutionState isn't already borrowed when running most TimeModel methods
///
/// This is not part of the public API, and may change or go away: it is public only for Shuttle's own tests.
#[doc(hidden)]
#[track_caller]
pub fn get_time_model() -> Rc<RefCell<dyn TimeModel>> {
    ExecutionState::with(|s| Rc::clone(&s.time_model))
}

/// Advances the clock by one scheduling step and wakes the timers that expire. Does nothing if the time model
/// doesn't need stepping (see [`TimeModel::needs_step`]), and while no task is running: during cleanup, and while
/// the scheduler wakes timers (whose wakers may reach a scheduling point).
pub(crate) fn step_time_model() {
    let Some(time_model) = ExecutionState::with(|state| {
        (state.time_model_needs_step && !state.in_cleanup() && !state.firing_timers)
            .then(|| Rc::clone(&state.time_model))
    }) else {
        return;
    };
    let expired = {
        let mut time_model = time_model.borrow_mut();
        time_model.step();
        time_model.take_expired()
    };
    for waker in expired {
        waker.wake();
    }
}

/// Wakes the timers that have expired. The wakers run after the borrow of the time model is released,
/// as a waker may call back into Shuttle, the time model included.
pub(crate) fn wake_expired_timers(time_model: &RefCell<dyn TimeModel>) {
    let expired = time_model.borrow_mut().take_expired();
    for waker in expired {
        waker.wake();
    }
}

pub use std::time::Duration;

/// Where the clocks of Shuttle's time models start in every execution. The value is arbitrary but not zero, so that
/// code can compute instants in the past, such as `Instant::now() - ttl`, as it can with a real clock.
pub(crate) const SIMULATED_EPOCH: std::time::Duration = std::time::Duration::from_secs(86400 * 365);

/// A Shuttle Instant
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Instant {
    /// Deterministically simulated clock time, represented by a Duration since an arbitrary epoch. The clock starts
    /// at the same instant in every execution, which is not the epoch itself.
    Simulated(std::time::Duration),
}

impl Instant {
    /// Returns Some(t) where t is the time self - duration if t can be represented as Instant (which means it’s inside the bounds of the underlying data structure), None otherwise.
    pub fn checked_sub(&self, duration: Duration) -> Option<Instant> {
        match self {
            Instant::Simulated(a) => a.checked_sub(duration).map(Instant::Simulated),
        }
    }

    /// Returns the amount of time elapsed from another instant to this one, or None if that instant is later than this one.
    /// Due to monotonicity bugs, even under correct logical ordering of the passed Instants, this method can return None.
    pub fn checked_duration_since(&self, earlier: Instant) -> Option<Duration> {
        match (self, earlier) {
            (Instant::Simulated(a), Instant::Simulated(b)) => a.checked_sub(b),
        }
    }

    /// Returns the amount of time elapsed from another instant to this one, or zero duration if that instant is later than
    /// this one.
    pub fn saturating_duration_since(&self, earlier: Instant) -> Duration {
        self.checked_duration_since(earlier)
            .unwrap_or(std::time::Duration::ZERO)
    }

    /// Returns Some(t) where t is the time self + duration if t can be represented as Instant (which means it's inside the bounds
    /// of the underlying data structure), None otherwise.
    pub fn checked_add(&self, duration: Duration) -> Option<Self> {
        match self {
            Instant::Simulated(a) => a.checked_add(duration).map(Instant::Simulated),
        }
    }
}

impl Instant {
    /// Returns an instant corresponding to “now”.
    pub fn now() -> Self {
        get_time_model().borrow().instant()
    }

    /// Returns `std` unchanged. This is tokio's `Instant::from_std`, for the tokio wrapper, whose `Instant` is this
    /// type: under Shuttle, `std::time::Instant` becomes [`Instant`] too, so converting between the two is a no-op.
    pub fn from_std(std: Instant) -> Instant {
        std
    }

    /// Returns `self` unchanged. This is tokio's `Instant::into_std` (see [`Instant::from_std`]).
    pub fn into_std(self) -> Instant {
        self
    }

    /// Cast this instant to a simulated time represented by a std::time::Duration
    pub fn unwrap_simulated(self) -> std::time::Duration {
        match self {
            Instant::Simulated(d) => d,
        }
    }

    /// Returns the amount of time elapsed from another instant to this one, or zero duration if that instant is later than
    /// this one, as `std::time::Instant::duration_since` does.
    pub fn duration_since(&self, earlier: Instant) -> Duration {
        self.saturating_duration_since(earlier)
    }

    /// Returns the amount of time elapsed since this instant, or zero duration if this instant is in the future.
    pub fn elapsed(&self) -> Duration {
        Instant::now().saturating_duration_since(*self)
    }

    /// An instant about 30 years from now, which stands in for deadlines too far away to represent. As in tokio, it is
    /// far enough away to never be reached by accident, and close enough that the clock can move there and on.
    pub(crate) fn far_future() -> Instant {
        const THIRTY_YEARS: std::time::Duration = std::time::Duration::from_secs(86400 * 365 * 30);
        Instant::Simulated(Instant::now().unwrap_simulated().saturating_add(THIRTY_YEARS))
    }

    /// The deadline `duration` after `self`, or `Instant::far_future()` if that is earlier or `self + duration` can't
    /// be represented. A timer that far out is never meant to fire, and capping it keeps the clock, which jumps to the
    /// next deadline when nothing else can run, away from the end of its range.
    #[doc(hidden)]
    pub fn deadline_after(self, duration: Duration) -> Instant {
        let far_future = Instant::far_future();
        self.checked_add(duration)
            .map_or(far_future, |deadline| deadline.min(far_future))
    }

    /// Returns t where t is the time self + duration if t can be represented as Instant otherwise it saturates to the maximum time value
    pub fn saturating_add(&self, duration: Duration) -> Self {
        self.checked_add(duration).unwrap_or(Instant::Simulated(Duration::MAX))
    }
}

impl Add<Duration> for Instant {
    type Output = Instant;

    fn add(self, other: Duration) -> Instant {
        self.checked_add(other)
            .expect("overflow when adding duration to instant")
    }
}

impl AddAssign<Duration> for Instant {
    fn add_assign(&mut self, other: Duration) {
        *self = *self + other
    }
}

impl Sub<Instant> for Instant {
    type Output = Duration;

    /// Returns the amount of time elapsed from another instant to this one, or zero duration if that instant is later
    /// than this one, as for `std::time::Instant`.
    fn sub(self, earlier: Instant) -> Duration {
        self.duration_since(earlier)
    }
}

impl SubAssign<Duration> for Instant {
    fn sub_assign(&mut self, other: Duration) {
        *self = *self - other
    }
}

impl Sub<Duration> for Instant {
    type Output = Instant;

    fn sub(self, other: Duration) -> Instant {
        self.checked_sub(other)
            .expect("overflow when subtracting duration from instant")
    }
}

impl Ord for Instant {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Instant::Simulated(a), Instant::Simulated(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for Instant {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Puts the current thread to sleep
/// Behavior of this function depends on the TimeModel provided to Shuttle. Under the default time model, every sleep,
/// including one of `Duration::ZERO`, is a scheduling point. Under the others, the thread waits for the sleep's timer
/// like an async sleep, so a sleep of `Duration::ZERO` completes at once, without a scheduling point.
pub fn sleep(dur: Duration) {
    // A destructor can sleep while its task unwinds, or while the execution is torn down. Nothing wakes a sleeper
    // once the execution has finished, so these sleeps are just a scheduling point, as every sleep was before time
    // models.
    if std::thread::panicking() || ExecutionState::with(|state| state.in_cleanup()) {
        thread::switch();
        return;
    }
    if get_time_model().borrow().sleep_is_a_scheduling_point() {
        let deadline = Instant::now().deadline_after(dur);
        thread::switch();
        // However long the thread waited to run again, at least its sleep has passed by now.
        move_clock_to(deadline);
        return;
    }
    crate::future::block_on(async_sleep(dur));
}

/// Moves the clock forward to `deadline`, unless it is there already, and wakes the timers that expire.
fn move_clock_to(deadline: Instant) {
    let time_model = get_time_model();
    let now = time_model.borrow().instant();
    if let Some(gap) = deadline.checked_duration_since(now).filter(|gap| !gap.is_zero()) {
        time_model.borrow_mut().advance(gap);
    }
    wake_expired_timers(&time_model);
}

/// Pauses the clock until [`resume`] or the end of the execution, as tokio's `time::pause` does: the clock stops
/// moving at scheduling points, but still moves on [`advance`] and to the next deadline when no task can run. Under
/// time models whose clock doesn't move at scheduling points, such as the default one, this changes nothing. Does
/// nothing outside an execution.
pub fn pause() {
    with_time_model_if_running(|time_model| time_model.pause());
}

/// Undoes [`pause`]. Does nothing outside an execution.
pub fn resume() {
    with_time_model_if_running(|time_model| time_model.resume());
}

fn with_time_model_if_running(f: impl FnOnce(&mut dyn TimeModel)) {
    if let Ok(time_model) = ExecutionState::try_with(|state| Rc::clone(&state.time_model)) {
        f(&mut *time_model.borrow_mut());
    }
}

/// Advances the current global time without putting the current thread to sleep
/// Behavior of this function depends on the TimeModel provided to Shuttle
pub fn advance(dur: Duration) {
    // The scheduling point comes first, as for every other visible operation, so that other tasks
    // can run before the clock jumps.
    thread::switch();
    let time_model = get_time_model();
    time_model.borrow_mut().advance(dur);
    wake_expired_timers(&time_model);
}

/// Returns a future which sleeps until the duration has elapsed
/// Behavior of this function depends on the TimeModel provided to Shuttle
///
/// Not part of Shuttle's public API: this is the timer behind [`sleep`], and the tokio wrapper's `sleep`, `timeout`
/// and `interval`.
#[doc(hidden)]
pub fn async_sleep(dur: Duration) -> Sleep {
    async_sleep_until(Instant::now().deadline_after(dur))
}

/// Returns a future which sleeps until the deadline is reached
/// Behavior of this function depends on the TimeModel provided to Shuttle
///
/// Not part of Shuttle's public API (see [`async_sleep`]).
#[doc(hidden)]
pub fn async_sleep_until(deadline: Instant) -> Sleep {
    let (id, execution) = ExecutionState::with(|state| {
        state.timer_id_counter += 1;
        (state.timer_id_counter, Arc::clone(&state.timer_context))
    });
    Sleep {
        id,
        execution,
        deadline,
        armed: false,
        registered: false,
        waker: None,
    }
}

/// A future which returns Poll::Pending until its deadline
///
/// Not part of Shuttle's public API (see [`async_sleep`]).
#[doc(hidden)]
#[derive(Debug)]
#[must_use = "futures do nothing unless you `.await` or poll them"]
pub struct Sleep {
    id: u64,
    execution: Arc<()>,
    deadline: Instant,
    // Whether the sleep has been polled or reset. tokio creates a sleep's timer only then, which `is_elapsed` reflects.
    armed: bool,
    registered: bool,
    // Keep the latest waker so reset can rearm the timer without another poll, even after it elapsed.
    waker: Option<Waker>,
}

impl Future for Sleep {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // A destructor can sleep while its task unwinds, or while the execution is torn down. The clock no longer
        // moves then, so nothing would wake the sleeper: as `sleep` does, sleep for just a scheduling point, as every
        // sleep did before time models.
        if std::thread::panicking() || ExecutionState::with(|state| state.in_cleanup()) {
            thread::switch();
            return Poll::Ready(());
        }
        let this = self.get_mut();
        this.armed = true;
        let result = this.register(cx.waker().clone());
        // Replace the saved waker after releasing the time-model borrow. In particular, dropping
        // the old waker's last reference may run user-defined destructors.
        if let Some(waker) = this.waker.as_mut() {
            waker.clone_from(cx.waker());
        } else {
            this.waker = Some(cx.waker().clone());
        }
        result
    }
}

impl Sleep {
    /// Returns the instant at which the future will complete.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Returns `true` if `Sleep` has elapsed.
    ///
    /// A `Sleep` instance is elapsed when the requested duration has elapsed, and it has been polled or reset. As with
    /// tokio's `Sleep`, a sleep that was never polled is not elapsed, even after its deadline.
    pub fn is_elapsed(&self) -> bool {
        self.armed && Instant::now() >= self.deadline
    }

    /// Resets the `Sleep` instance to a new deadline.
    pub fn reset(self: Pin<&mut Self>, deadline: Instant) {
        let this = self.get_mut();
        this.deadline = deadline;
        this.armed = true;
        if let Some(waker) = this.waker.clone() {
            if this.register(waker).is_ready() {
                // A reset to an elapsed deadline must wake a previously pending waiter. Do this
                // after releasing the time-model borrow, as the waker may access the runtime.
                this.waker.as_ref().unwrap().wake_by_ref();
            }
        }
    }

    fn register(&mut self, waker: Waker) -> Poll<()> {
        let time_model = ExecutionState::with(|state| {
            assert!(
                Arc::ptr_eq(&self.execution, &state.timer_context),
                "timer used outside the execution that created it"
            );
            Rc::clone(&state.time_model)
        });
        let result = time_model.borrow_mut().register_sleep(self.deadline, self.id, waker);
        self.registered = result.is_pending();
        result
    }

    /// Releases the sleep's timer, so that it no longer wakes the task or moves the clock, until the sleep is polled
    /// or reset again.
    #[doc(hidden)]
    pub fn cancel(&mut self) {
        if std::mem::take(&mut self.registered) {
            // A timer can outlive its execution. Never remove a later execution's registration
            // just because it reused the same timer id.
            if let Ok(Some(time_model)) = ExecutionState::try_with(|state| {
                Arc::ptr_eq(&self.execution, &state.timer_context).then(|| Rc::clone(&state.time_model))
            }) {
                time_model.borrow_mut().unregister_sleep(self.id);
            }
        }
        // Release the saved waker outside the time-model borrow, just as in poll.
        self.waker = None;
    }
}

impl Drop for Sleep {
    fn drop(&mut self) {
        self.cancel();
    }
}
