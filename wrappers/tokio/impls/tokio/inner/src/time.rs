//! Shuttle's version of `tokio::time`, built on Shuttle's time model (see [`shuttle::time`]). [`Instant`], [`Sleep`],
//! [`pause`] and [`resume`] are Shuttle's, under tokio's names; [`Timeout`] and [`Interval`] are built on [`Sleep`].
//!
//! [`Instant::now`] returns the simulated time of the current execution, and [`sleep`], [`timeout`] and [`interval`]
//! complete when the time model's clock reaches their deadlines. How that clock moves depends on the time model of the
//! test: under the default one, that of `Runner::new` and the `check_*` functions, it moves only on [`advance`], at a
//! `std::thread::sleep`, or to the next deadline when no task can run, so a sleeping task runs again once every other
//! task is blocked or done. Other time models can be chosen with `Runner::new_with_time_model`.
//!
//! Besides firing at their deadlines, timeouts can be expired on demand with [`trigger_timeouts`].

use pin_project::{pin_project, pinned_drop};
use shuttle::current::{get_current_task, with_labels_for_task, Labels, TaskId};
use shuttle_engine::runtime::execution::ExecutionState;
use shuttle_engine::runtime::storage::StorageKey;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll, Waker};
use tracing::trace;

#[doc(inline)]
pub use shuttle::time::{async_sleep as sleep, async_sleep_until as sleep_until, pause, resume, Sleep};
pub use std::time::Duration;
pub use tokio::time::MissedTickBehavior;

/// Moves the clock of Shuttle's time model forward by `duration`, like tokio's `advance`.
pub async fn advance(duration: Duration) {
    shuttle::time::advance(duration);
}

/// Shuttle's simulated `Instant`, which has the API of tokio's: [`Instant::now`] reads the clock of the time model.
/// Under Shuttle, `std::time::Instant` is this same type, so [`Instant::from_std`] and [`Instant::into_std`] are
/// no-ops.
pub use shuttle::time::Instant;

// Timeouts complete when their deadline passes under the time model. Test frameworks can also expire them on demand:
// a trigger expires the timeouts of the tasks whose labels it matches. This is achieved by remembering the task that
// requested each timeout.
// The following table records (1) the set of all currently active
// timeouts, as well as (2) the set of all registered expiry triggers.
// It lives in the execution's storage, so that each execution starts
// with no timeouts and no triggers.

// The address of this static identifies the table in the execution's storage
static TIMEOUT_TABLE: u8 = 0;

fn with_timeout_table<R>(f: impl FnOnce(&Map) -> R) -> R {
    let key = StorageKey(&TIMEOUT_TABLE as *const u8 as usize, 0x5);
    let table = ExecutionState::with(|state| {
        if state.get_storage::<_, Map>(key).is_none() {
            state.init_storage(key, Map::default());
        }
        state.get_storage::<_, Map>(key).unwrap() as *const Map
    });
    // SAFETY: The storage keeps the table at the same address until the end of the execution,
    // as for a `lazy_static` value. `f` runs outside of `ExecutionState::with`, so it can call
    // `with_labels_for_task`.
    f(unsafe { &*table })
}

#[derive(Default)]
struct Map {
    inner: Mutex<InnerMap>,
}

#[derive(Default)]
struct InnerMap {
    // Timeouts that are currently active.  Each timeout is assigned a unique slot, which
    // can be used to look up the timeout in the BTreeMap.
    entries: BTreeMap<usize, TimeoutEntry>,
    // The next available slot
    next_slot: usize,
    // The set of triggers that have already expired
    #[allow(clippy::type_complexity)]
    triggers: Vec<Box<dyn Fn(&Labels) -> bool>>,
}

#[derive(Debug)]
struct TimeoutEntry {
    task_id: TaskId,
    state: TimeoutState,
}

#[derive(Debug)]
enum TimeoutState {
    Waiting(Option<Waker>),
    Expired,
}

// SAFETY: We are running single-threaded, and all accesses to the InnerMap are guarded
// by a std::sync::Mutex.
unsafe impl Send for Map {}
unsafe impl Sync for Map {}

/// Expire all current and future timeouts requested by tasks whose tags match the
/// given predicate.
///
/// The trigger lasts until the end of the execution, or until [`clear_triggers`]. It
/// takes effect in the same step as the caller's previous operation. To have Shuttle
/// explore the trigger at different points of the other tasks, call this function
/// from a task of its own.
pub fn trigger_timeouts<F>(trigger: F)
where
    F: Fn(&Labels) -> bool + 'static,
{
    let wakers = with_timeout_table(|table| {
        let mut map = table.inner.lock().unwrap();
        let mut wakers = vec![];
        for TimeoutEntry { task_id, state } in map.entries.values_mut() {
            let task_name = format!("{task_id:?}");
            with_labels_for_task(*task_id, |labels| {
                if trigger(labels) {
                    trace!("triggering timeout for task {}", task_name);
                    match state {
                        TimeoutState::Expired => {}
                        TimeoutState::Waiting(waker) => {
                            if let Some(waker) = waker {
                                wakers.push(waker.clone());
                            }
                        }
                    }
                    *state = TimeoutState::Expired;
                }
            });
        }
        map.triggers.push(Box::new(trigger));
        drop(map);
        wakers
    });
    for waker in wakers {
        waker.wake();
    }
}

/// Clear all timeout triggers. Like [`trigger_timeouts`], this takes effect in the
/// same step as the caller's previous operation.
pub fn clear_triggers() {
    with_timeout_table(|table| {
        table.inner.lock().unwrap().triggers.clear();
    });
}

/// The future returned by [`timeout`] and [`timeout_at`].
///
/// It completes with [`error::Elapsed`] when its deadline passes under Shuttle's time model, or when a trigger of
/// [`trigger_timeouts`] matches the task that created it.
#[pin_project(PinnedDrop)]
#[derive(Debug)]
#[must_use = "futures do nothing unless you `.await` or poll them"]
pub struct Timeout<F> {
    slot: usize,
    #[pin]
    future: F,
    #[pin]
    delay: Sleep,
}

impl<F> Future for Timeout<F>
where
    F: Future,
{
    type Output = Result<F::Output, error::Elapsed>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // We want expiry triggers to take effect as soon as possible.  So we check
        // if a timeout has been expired before polling the underlying future.
        // If the future returns `Pending`, we check again in case we
        // invoked the trigger while the future was being polled.
        let slot = self.slot;
        let timed_out = with_timeout_table(|table| {
            let map = table.inner.lock().unwrap();
            let entry = map.entries.get(&slot).unwrap();
            matches!(entry.state, TimeoutState::Expired)
        });
        let mut this = self.project();
        if timed_out {
            this.delay.get_mut().cancel();
            return Poll::Ready(Err(error::Elapsed::new()));
        }
        if let Poll::Ready(r) = this.future.poll(cx) {
            this.delay.get_mut().cancel();
            return Poll::Ready(Ok(r));
        }
        let triggered = with_timeout_table(|table| {
            let mut map = table.inner.lock().unwrap();
            let TimeoutEntry { state, .. } = map.entries.get_mut(&slot).unwrap();
            match state {
                TimeoutState::Expired => true,
                TimeoutState::Waiting(waker) => {
                    *waker = Some(cx.waker().clone());
                    false
                }
            }
        });
        if triggered {
            this.delay.get_mut().cancel();
            return Poll::Ready(Err(error::Elapsed::new()));
        }
        match this.delay.as_mut().poll(cx) {
            Poll::Ready(()) => {
                this.delay.get_mut().cancel();
                Poll::Ready(Err(error::Elapsed::new()))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

#[pinned_drop]
impl<F> PinnedDrop for Timeout<F> {
    fn drop(self: Pin<&mut Self>) {
        // On drop, remove the associated entry from the timeout table, which only exists while the
        // execution runs
        if ExecutionState::should_stop() {
            return;
        }
        with_timeout_table(|table| {
            let mut map = table.inner.lock().unwrap();
            if let Some(e) = map.entries.remove(&self.slot) {
                trace!("removed entry {:?} at slot {}", e, self.slot);
            }
        });
    }
}

fn timeout_inner<F>(delay: Sleep, future: F) -> Timeout<F>
where
    F: Future,
{
    let slot = {
        let task_id = get_current_task().expect("TaskId should be defined");
        // We save the debug name of the task up-front, to avoid a double-borrow of the
        // underlying Label storage in Shuttle (needed for `with_labels_for_task`).
        let task_name = format!("{task_id:?}");
        with_labels_for_task(task_id, |labels| {
            with_timeout_table(|table| {
                let mut map = table.inner.lock().unwrap();
                let state = if map.triggers.iter().any(|trigger| trigger(labels)) {
                    TimeoutState::Expired
                } else {
                    TimeoutState::Waiting(None)
                };
                let slot = map.next_slot;
                map.next_slot += 1;
                trace!(
                    "Registering {}timeout for task {} in slot {}",
                    match &state {
                        TimeoutState::Expired => "(expired) ",
                        TimeoutState::Waiting(_) => "",
                    },
                    task_name,
                    slot
                );
                let entry = TimeoutEntry { task_id, state };
                map.entries.insert(slot, entry);
                slot
            })
        })
    };
    Timeout { slot, future, delay }
}

/// Requires a `Future` to complete before the specified duration has elapsed.
pub fn timeout<T>(duration: Duration, future: T) -> Timeout<T>
where
    T: Future,
{
    timeout_inner(sleep(duration), future)
}

/// Requires a `Future` to complete before the specified instant in time.
pub fn timeout_at<T>(deadline: Instant, future: T) -> Timeout<T>
where
    T: Future,
{
    timeout_inner(sleep_until(deadline), future)
}

pub mod error {
    /// Errors returned by `Timeout`.
    ///
    /// This error is returned when a timeout expires before the function was able
    /// to finish.
    #[derive(Debug, Default, PartialEq, Eq)]
    pub struct Elapsed(());

    // ===== impl Elapsed =====

    impl Elapsed {
        // Note that this is not `pub` in Tokio. We expose it to enable modelling of timeouts.
        pub fn new() -> Self {
            Elapsed(())
        }
    }

    impl std::fmt::Display for Elapsed {
        fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            "deadline has elapsed".fmt(fmt)
        }
    }

    impl std::error::Error for Elapsed {}

    impl From<Elapsed> for std::io::Error {
        fn from(_err: Elapsed) -> std::io::Error {
            std::io::ErrorKind::TimedOut.into()
        }
    }
}

/// Interval returned by [`interval`] and [`interval_at`]. It ticks when the clock of Shuttle's time model reaches each
/// tick's deadline.
#[derive(Debug)]
pub struct Interval {
    period: Duration,
    missed_tick_behavior: MissedTickBehavior,
    // Due at the next tick.
    sleep: Sleep,
    // How many more ticks the interval may complete (see `interval_at`).
    remaining_ticks: usize,
}

/// Creates new [`Interval`] that yields with interval of `period`. The first
/// tick completes immediately.
///
/// # Panics
///
/// Panics if `period` is zero.
pub fn interval(period: Duration) -> Interval {
    interval_at(Instant::now(), period)
}

/// Creates new [`Interval`] that yields with interval of `period` with the
/// first tick completing at `start`. The default [`MissedTickBehavior`] is
/// [`Burst`](MissedTickBehavior::Burst), but this can be configured
/// by calling [`set_missed_tick_behavior`](Interval::set_missed_tick_behavior).
///
/// An interval will tick indefinitely. At any time, the [`Interval`] value can
/// be dropped. This cancels the interval.
///
/// To limit how often each interval ticks, set the environment variable `SHUTTLE_INTERVAL_TICKS` to the number of
/// ticks. After that many, the interval never ticks again, as after [`Interval::disable`]. (Setting it to 0 means
/// intervals never tick.)
///
/// # Panics
///
/// Panics if `period` is zero.
pub fn interval_at(start: Instant, period: Duration) -> Interval {
    assert!(period > Duration::ZERO, "`period` must be non-zero.");
    let remaining_ticks = std::env::var("SHUTTLE_INTERVAL_TICKS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(usize::MAX);
    Interval {
        period,
        missed_tick_behavior: MissedTickBehavior::default(),
        sleep: sleep_until(start),
        remaining_ticks,
    }
}

/// The deadline of the next tick after the tick due at `missed` completed late, at `now`. A tick is missed when it
/// completes more than 5ms after it was due, as in tokio.
fn next_deadline(behavior: MissedTickBehavior, missed: Instant, now: Instant, period: Duration) -> Instant {
    match behavior {
        MissedTickBehavior::Burst => missed.deadline_after(period),
        MissedTickBehavior::Delay => now.deadline_after(period),
        MissedTickBehavior::Skip => {
            let behind = u64::try_from((now - missed).as_nanos() % period.as_nanos())
                .expect("too much time has elapsed since the interval was supposed to tick");
            now.deadline_after(period) - Duration::from_nanos(behind)
        }
    }
}

impl Interval {
    /// Completes when the next instant in the interval has been reached.
    pub async fn tick(&mut self) -> Instant {
        std::future::poll_fn(|cx| self.poll_tick(cx)).await
    }

    /// Polls for the next instant in the interval to be reached.
    pub fn poll_tick(&mut self, cx: &mut Context<'_>) -> Poll<Instant> {
        if self.remaining_ticks == 0 {
            return Poll::Pending;
        }
        let deadline = self.sleep.deadline();
        if Pin::new(&mut self.sleep).poll(cx).is_pending() {
            return Poll::Pending;
        }
        self.remaining_ticks -= 1;
        let now = Instant::now();
        let next = if now > deadline.deadline_after(Duration::from_millis(5)) {
            next_deadline(self.missed_tick_behavior, deadline, now, self.period)
        } else {
            deadline.deadline_after(self.period)
        };
        Pin::new(&mut self.sleep).reset(next);
        Poll::Ready(deadline)
    }

    /// Returns the [`MissedTickBehavior`] strategy currently being used.
    pub fn missed_tick_behavior(&self) -> MissedTickBehavior {
        self.missed_tick_behavior
    }

    /// Sets the [`MissedTickBehavior`] strategy that should be used.
    pub fn set_missed_tick_behavior(&mut self, behavior: MissedTickBehavior) {
        self.missed_tick_behavior = behavior;
    }

    /// Resets the interval to complete one period after the current time.
    pub fn reset(&mut self) {
        Pin::new(&mut self.sleep).reset(Instant::now().deadline_after(self.period));
    }

    /// Disables the interval: it never ticks again, and its timer no longer moves the clock. This is not part of
    /// tokio's API.
    pub fn disable(&mut self) {
        self.remaining_ticks = 0;
        self.sleep.cancel();
    }

    /// Returns the period of the interval.
    pub fn period(&self) -> Duration {
        self.period
    }
}
