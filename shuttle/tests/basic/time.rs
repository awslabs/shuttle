use shuttle::scheduler::{DfsScheduler, RandomScheduler};
use shuttle::time::constant_stepped::ConstantSteppedTimeModel;
use shuttle::time::{async_sleep, Duration, Instant};
use shuttle::{future, thread, Config, Runner};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use test_log::test;
use tracing::trace;

#[test]
fn test_stepped_blocking_sleep() {
    let time_model = ConstantSteppedTimeModel::new(std::time::Duration::from_micros(10));
    let scheduler = RandomScheduler::new(10);
    let runner = Runner::new_with_time_model(scheduler, time_model, Config::new());
    runner.run(|| {
        let start = Instant::now();
        thread::sleep(Duration::from_millis(50) + Duration::from_millis(50));
        let elapsed = start.elapsed();
        assert!(elapsed.as_millis() == 100);
    });
}

/// This test includes 3 scheduling points which should advance the global time:
/// - 1 spawn and 1 yield on the main thread
/// - 1 yield on the child thread
///
/// Thus with a stepped time, it should be possible for either side of the condition to be met:
/// - True => both threads have executed (3 events * time_step)
/// - False => only the main thread has executed (2 events * time_step)
#[test]
fn test_stepped_elapsed_time() {
    let less_than_count = Arc::new(AtomicUsize::new(0));
    let greater_than_count = Arc::new(AtomicUsize::new(0));

    let time_step = Duration::from_micros(10);

    let time_model = ConstantSteppedTimeModel::new(std::time::Duration::from_micros(10));
    let scheduler = DfsScheduler::new(None, false);
    let runner = Runner::new_with_time_model(scheduler, time_model, Config::new());

    let less_count_inner = less_than_count.clone();
    let greater_count_inner = greater_than_count.clone();

    runner.run(move || {
        let start = Instant::now();
        thread::spawn(|| {
            thread::yield_now();
        });
        thread::yield_now();
        let elapsed = start.elapsed();
        trace!("elapsed {:?}", elapsed);

        if elapsed > 2 * time_step {
            greater_count_inner.fetch_add(1, Ordering::SeqCst);
        } else {
            less_count_inner.fetch_add(1, Ordering::SeqCst);
        }
    });

    let less_count = less_than_count.load(Ordering::SeqCst);
    let greater_count = greater_than_count.load(Ordering::SeqCst);

    assert!(
        less_count > 0,
        "Expected some executions with elapsed <= {:?}, got {}",
        time_step * 2,
        less_count
    );
    assert!(
        greater_count > 0,
        "Expected some executions with elapsed > {:?}, got {}",
        time_step * 2,
        greater_count
    );
}

#[test]
fn test_stepped_async_sleep() {
    let time_model = ConstantSteppedTimeModel::new(std::time::Duration::from_micros(10));
    let scheduler = RandomScheduler::new(10);
    let runner = Runner::new_with_time_model(scheduler, time_model, Config::new());
    runner.run(|| {
        future::block_on(async {
            let start = Instant::now();
            async_sleep(Duration::from_millis(50)).await;
            let elapsed = start.elapsed();
            assert_eq!(elapsed.as_millis(), 50);
        });
    });
}

/// Probabilistically force a switch for random schedulers [P(no switch) = 1/T^bound for T threads]
/// Returns true if the condition ever holds while spinning.
fn spin_switch_and_get_any<F>(condition: F) -> bool
where
    F: Fn() -> bool,
{
    let bound = 10000;
    for _ in 0..bound {
        thread::yield_now();
        if condition() {
            return true;
        };
    }
    false
}

#[test]
fn test_stepped_sleep_woken_by_thread_steps() {
    let time_model = ConstantSteppedTimeModel::new(std::time::Duration::from_millis(10));
    let scheduler = RandomScheduler::new(10);
    let runner = Runner::new_with_time_model(scheduler, time_model, Config::new());

    runner.run(|| {
        let start = Instant::now();
        let woken_at = Arc::new(std::sync::Mutex::new(None));
        let sleep_completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sleep_completed_clone = sleep_completed.clone();
        let woken_at_clone = woken_at.clone();

        thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            *woken_at_clone.lock().unwrap() = Some(Instant::now());
            sleep_completed_clone.store(true, Ordering::SeqCst);
        });

        // Take many steps to advance time and wake the sleeping thread. Only this thread takes steps while the other
        // one sleeps, so it takes at least 10 of them, at 10ms each.
        let yields = std::cell::Cell::new(0);
        assert!(spin_switch_and_get_any(|| {
            yields.set(yields.get() + 1);
            sleep_completed.load(Ordering::SeqCst)
        }));
        assert!(yields.get() >= 10, "woke after {} yields", yields.get());
        assert!(woken_at.lock().unwrap().unwrap() - start >= Duration::from_millis(100));
    });
}

mod regressions {
    use super::*;
    use futures::future::poll_fn;
    use shuttle::time::{advance, get_time_model};
    use std::future::Future;
    use std::task::{Context, Wake, Waker};
    use test_log::test;

    /// Moves the clock to the next deadline and wakes the timers that expire there, as the scheduler does
    /// when no task is runnable. Returns false if no timer is registered.
    fn fire_next_timer() -> bool {
        let time_model = get_time_model();
        let expired = {
            let mut time_model = time_model.borrow_mut();
            if !time_model.advance_to_next_deadline() {
                return false;
            }
            time_model.take_expired()
        };
        expired.into_iter().for_each(Waker::wake);
        true
    }

    #[derive(Default)]
    struct CountWake(AtomicUsize);

    impl Wake for CountWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn completed_sleep_reports_elapsed_at_its_deadline() {
        shuttle::check_random(
            || {
                future::block_on(async {
                    let mut sleep = Box::pin(async_sleep(Duration::from_millis(10)));
                    sleep.as_mut().await;
                    assert_eq!(Instant::now(), sleep.deadline());
                    assert!(sleep.is_elapsed());
                    // As in tokio, a sleep is elapsed only once it has been polled or reset.
                    let mut zero = Box::pin(async_sleep(Duration::ZERO));
                    assert!(!zero.is_elapsed());
                    zero.as_mut().await;
                    assert!(zero.is_elapsed());
                    let mut reset = Box::pin(async_sleep(Duration::from_secs(1)));
                    reset.as_mut().reset(Instant::now());
                    assert!(reset.is_elapsed());
                    reset.as_mut().reset(Instant::now() + Duration::from_secs(1));
                    assert!(!reset.is_elapsed());
                });
            },
            1,
        );
    }

    #[test]
    fn resetting_a_pending_sleep_updates_its_wakeup() {
        shuttle::check_random(
            || {
                future::block_on(async {
                    let start = Instant::now();
                    let mut sleep = Box::pin(async_sleep(Duration::from_secs(10)));
                    let mut reset = false;
                    poll_fn(|cx| {
                        let result = sleep.as_mut().poll(cx);
                        if !reset {
                            sleep.as_mut().reset(start + Duration::from_secs(1));
                            reset = true;
                        }
                        result
                    })
                    .await;
                    assert_eq!(start.elapsed(), Duration::from_secs(1));
                });
            },
            1,
        );
    }

    #[test]
    fn resetting_a_completed_sleep_registers_the_next_wakeup() {
        shuttle::check_random(
            || {
                let start = Instant::now();
                let counts = Arc::new(CountWake::default());
                let waker = Waker::from(counts.clone());
                let mut cx = Context::from_waker(&waker);
                let mut sleep = std::pin::pin!(async_sleep(Duration::from_secs(1)));
                assert!(sleep.as_mut().poll(&mut cx).is_pending());
                advance(Duration::from_secs(1));
                assert_eq!(counts.0.load(Ordering::SeqCst), 1);
                assert!(sleep.as_mut().poll(&mut cx).is_ready());
                sleep.as_mut().reset(start + Duration::from_secs(3));
                // Reset must arm the timer even without another poll.
                advance(Duration::from_secs(2));
                assert_eq!(counts.0.load(Ordering::SeqCst), 2);
                assert!(sleep.as_mut().poll(&mut cx).is_ready());
            },
            1,
        );
    }

    #[test]
    fn resetting_to_an_elapsed_deadline_wakes_the_waiter() {
        shuttle::check_random(
            || {
                let counts = Arc::new(CountWake::default());
                let waker = Waker::from(counts.clone());
                let mut cx = Context::from_waker(&waker);
                let mut sleep = std::pin::pin!(async_sleep(Duration::from_secs(10)));
                assert!(sleep.as_mut().poll(&mut cx).is_pending());
                sleep.as_mut().reset(Instant::now());
                assert_eq!(counts.0.load(Ordering::SeqCst), 1);
                assert!(sleep.as_mut().poll(&mut cx).is_ready());
                assert!(!fire_next_timer());
            },
            1,
        );
    }

    #[test]
    fn extending_a_sleep_removes_the_old_deadline() {
        shuttle::check_random(
            || {
                let start = Instant::now();
                let counts = Arc::new(CountWake::default());
                let waker = Waker::from(counts.clone());
                let mut cx = Context::from_waker(&waker);
                let mut sleep = std::pin::pin!(async_sleep(Duration::from_secs(10)));
                assert!(sleep.as_mut().poll(&mut cx).is_pending());
                sleep.as_mut().reset(start + Duration::from_secs(20));
                assert!(fire_next_timer());
                assert_eq!(start.elapsed(), Duration::from_secs(20));
                assert_eq!(counts.0.load(Ordering::SeqCst), 1);
                assert!(sleep.as_mut().poll(&mut cx).is_ready());
            },
            1,
        );
    }

    #[test]
    fn dropping_sleep_releases_its_waker_and_deadline() {
        shuttle::check_random(
            || {
                let start = Instant::now();
                let counts = Arc::new(CountWake::default());
                let waker = Waker::from(counts.clone());
                let mut cx = Context::from_waker(&waker);
                let mut sleep = Box::pin(async_sleep(Duration::from_secs(3600)));
                for _ in 0..100 {
                    assert!(sleep.as_mut().poll(&mut cx).is_pending());
                }
                assert!(Arc::strong_count(&counts) > 2);
                drop(sleep);
                assert_eq!(Arc::strong_count(&counts), 2);
                assert!(!fire_next_timer());
                assert_eq!(Instant::now(), start);
            },
            1,
        );
    }

    #[test]
    fn sleep_wakes_only_the_latest_registered_waker() {
        shuttle::check_random(
            || {
                let first = Arc::new(CountWake::default());
                let second = Arc::new(CountWake::default());
                let first_waker = Waker::from(first.clone());
                let second_waker = Waker::from(second.clone());
                let mut sleep = std::pin::pin!(async_sleep(Duration::from_secs(1)));
                assert!(sleep.as_mut().poll(&mut Context::from_waker(&first_waker)).is_pending());
                assert!(sleep
                    .as_mut()
                    .poll(&mut Context::from_waker(&second_waker))
                    .is_pending());
                advance(Duration::from_secs(1));
                assert_eq!(first.0.load(Ordering::SeqCst), 0);
                assert_eq!(second.0.load(Ordering::SeqCst), 1);
            },
            1,
        );
    }

    #[test]
    fn dropping_a_timer_from_an_old_execution_does_not_cancel_a_new_timer() {
        let saved = Arc::new(std::sync::Mutex::new(None));
        let old = saved.clone();
        shuttle::check_random(
            move || {
                let mut sleep = Box::pin(async_sleep(Duration::from_secs(10)));
                assert!(sleep
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending());
                *old.lock().unwrap() = Some(sleep);
            },
            1,
        );

        shuttle::check_random(
            move || {
                future::block_on(async {
                    let start = Instant::now();
                    let mut sleep = Box::pin(async_sleep(Duration::from_secs(1)));
                    poll_fn(|cx| {
                        let result = sleep.as_mut().poll(cx);
                        // Timer ids restart in each execution. Dropping the old timer must not
                        // deregister the current execution's timer with that same id.
                        drop(saved.lock().unwrap().take());
                        result
                    })
                    .await;
                    assert_eq!(start.elapsed(), Duration::from_secs(1));
                });
            },
            1,
        );
    }
}

/// The time model wakes timers both from the scheduler, when no task is runnable, and at the end of a scheduling step.
/// A waker may call back into Shuttle, so these tests use wakers that do.
mod wakers {
    use super::*;
    use shuttle::sync::atomic::AtomicBool;
    use shuttle::sync::mpsc::{sync_channel, SyncSender};
    use std::future::Future;
    use std::pin::{pin, Pin};
    use std::sync::Mutex as StdMutex;
    use std::task::{Context, Poll, Wake, Waker};
    use test_log::test;

    /// The `Wake` example from the std docs, with Shuttle's threads. `Thread::unpark` is a scheduling point.
    struct ThreadWaker(thread::Thread);

    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    fn park_block_on<T>(fut: impl Future<Output = T>) -> T {
        let mut fut = pin!(fut);
        let waker = Arc::new(ThreadWaker(thread::current())).into();
        let mut cx = Context::from_waker(&waker);
        loop {
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(res) => return res,
                Poll::Pending => thread::park(),
            }
        }
    }

    #[test]
    fn unpark_waker_woken_while_no_task_is_runnable() {
        shuttle::check_random(|| park_block_on(async_sleep(Duration::from_millis(1))), 10);
    }

    #[test]
    fn unpark_waker_woken_at_a_scheduling_step() {
        let time_model = ConstantSteppedTimeModel::new(std::time::Duration::from_micros(10));
        Runner::new_with_time_model(RandomScheduler::new(10), time_model, Config::new()).run(|| {
            let spinner = thread::spawn(|| {
                for _ in 0..100 {
                    thread::yield_now();
                }
            });
            park_block_on(async_sleep(Duration::from_micros(50)));
            spinner.join().unwrap();
        });
    }

    /// Sets a Shuttle atomic, which is a scheduling point.
    struct FlagWaker(AtomicBool);

    impl Wake for FlagWaker {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    // `thread::sleep` blocks under the frozen model, so the timer fires from the run loop.
    #[test]
    fn atomic_flag_waker() {
        let time_model = shuttle::time::frozen::FrozenTimeModel::new();
        Runner::new_with_time_model(RandomScheduler::new(10), time_model, Config::new()).run(|| {
            let flag = Arc::new(FlagWaker(AtomicBool::new(false)));
            let waker = Waker::from(flag.clone());
            let mut cx = Context::from_waker(&waker);
            let mut sleep = pin!(async_sleep(Duration::from_millis(1)));
            assert!(sleep.as_mut().poll(&mut cx).is_pending());
            thread::sleep(Duration::from_millis(2));
            assert!(flag.0.load(Ordering::SeqCst));
            assert!(sleep.as_mut().poll(&mut cx).is_ready());
        });
    }

    type BoxFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

    /// A task of an executor that runs tasks it receives on a Shuttle channel. Its waker sends the task again.
    struct ChannelTask {
        future: StdMutex<Option<BoxFuture>>,
        queue: SyncSender<Arc<ChannelTask>>,
    }

    impl Wake for ChannelTask {
        fn wake(self: Arc<Self>) {
            self.queue.send(self.clone()).expect("queue full");
        }
    }

    #[test]
    fn channel_executor_waker() {
        shuttle::check_random(
            || {
                let (tx, rx) = sync_channel::<Arc<ChannelTask>>(16);
                let task = Arc::new(ChannelTask {
                    future: StdMutex::new(Some(Box::pin(async_sleep(Duration::from_millis(1))))),
                    queue: tx.clone(),
                });
                tx.send(task).unwrap();
                drop(tx);
                // The waker holds a sender, so stop once the only task is done.
                while let Ok(task) = rx.recv() {
                    let mut slot = task.future.lock().unwrap();
                    let mut future = slot.take().unwrap();
                    let waker = Waker::from(task.clone());
                    if future.as_mut().poll(&mut Context::from_waker(&waker)).is_ready() {
                        break;
                    }
                    *slot = Some(future);
                }
            },
            10,
        );
    }

    /// Records when it was woken, then wakes the task.
    struct StampWaker(StdMutex<Option<Instant>>, Waker);

    impl Wake for StampWaker {
        fn wake(self: Arc<Self>) {
            *self.0.lock().unwrap() = Some(Instant::now());
            self.1.wake_by_ref();
        }
    }

    #[test]
    fn waker_reads_the_clock() {
        for step in [std::time::Duration::ZERO, std::time::Duration::from_micros(10)] {
            let runner = Runner::new_with_time_model(
                RandomScheduler::new(10),
                ConstantSteppedTimeModel::new(step),
                Config::new(),
            );
            runner.run(|| {
                future::block_on(async {
                    let start = Instant::now();
                    let mut sleep = pin!(async_sleep(Duration::from_millis(1)));
                    let mut stamp = None;
                    futures::future::poll_fn(|cx| {
                        let waker = stamp
                            .get_or_insert_with(|| Arc::new(StampWaker(StdMutex::new(None), cx.waker().clone())))
                            .clone();
                        sleep.as_mut().poll(&mut Context::from_waker(&Waker::from(waker)))
                    })
                    .await;
                    let woken_at = stamp.unwrap().0.lock().unwrap().unwrap();
                    assert!(woken_at - start >= Duration::from_millis(1));
                });
            });
        }
    }
}

mod advance {
    use super::*;
    use shuttle::sync::atomic::AtomicBool;
    use shuttle::time::frozen::FrozenTimeModel;
    use shuttle::time::{advance, TimeModel};
    use std::collections::HashSet;
    use std::future::Future;
    use std::sync::Mutex as StdMutex;
    use std::task::Waker;
    use test_log::test;

    // Other tasks can run between the caller's previous operation and the clock jump, as `advance` has its
    // scheduling point first.
    #[test]
    fn scheduling_point_comes_before_the_clock_jump() {
        let seen = Arc::new(StdMutex::new(HashSet::new()));
        let seen_inner = seen.clone();
        Runner::new(DfsScheduler::new(None, false), Config::new()).run(move || {
            let start = Instant::now();
            let flag = Arc::new(AtomicBool::new(false));
            let child = {
                let flag = flag.clone();
                thread::spawn(move || (flag.load(Ordering::SeqCst), start.elapsed()))
            };
            flag.store(true, Ordering::SeqCst);
            advance(Duration::from_secs(10));
            seen_inner.lock().unwrap().insert(child.join().unwrap());
        });
        let seen = seen.lock().unwrap();
        assert!(seen.contains(&(true, Duration::ZERO)), "{seen:?}");
        assert!(seen.contains(&(true, Duration::from_secs(10))), "{seen:?}");
    }

    // A sleeper whose deadline `advance` passes is runnable right away, so another task can see its effects
    // before the caller's next operation.
    #[test]
    fn wakes_the_timers_it_passes() {
        let woke_first = Arc::new(AtomicUsize::new(0));
        let woke_first_inner = woke_first.clone();
        let runner = Runner::new_with_time_model(DfsScheduler::new(None, false), FrozenTimeModel::new(), Config::new());
        runner.run(move || {
            let flag = Arc::new(AtomicBool::new(false));
            let child = {
                let flag = flag.clone();
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(10));
                    flag.store(true, Ordering::SeqCst);
                })
            };
            advance(Duration::from_millis(20));
            if flag.load(Ordering::SeqCst) {
                woke_first_inner.fetch_add(1, Ordering::SeqCst);
            }
            child.join().unwrap();
        });
        assert!(woke_first.load(Ordering::SeqCst) > 0);
    }

    /// A model with a manual clock: `step` does nothing.
    #[derive(Debug, Default)]
    struct ManualClock(FrozenTimeModel);

    impl TimeModel for ManualClock {
        fn advance_to_next_deadline(&mut self) -> bool {
            self.0.advance_to_next_deadline()
        }
        fn new_execution(&mut self) {
            self.0.new_execution()
        }
        fn step(&mut self) {}
        fn instant(&self) -> Instant {
            self.0.instant()
        }
        fn pause(&mut self) {}
        fn resume(&mut self) {}
        fn advance(&mut self, duration: Duration) {
            self.0.advance(duration)
        }
        fn register_sleep(&mut self, deadline: Instant, id: u64, waker: Waker) -> std::task::Poll<()> {
            self.0.register_sleep(deadline, id, waker)
        }
        fn unregister_sleep(&mut self, id: u64) {
            self.0.unregister_sleep(id)
        }
        fn take_expired(&mut self) -> Vec<Waker> {
            self.0.take_expired()
        }
    }

    #[derive(Default)]
    struct CountWake(AtomicUsize);

    impl std::task::Wake for CountWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    // Shuttle fires the timers after every clock change, so a model doesn't have to.
    #[test]
    fn manual_clock_model_wakes_sleepers() {
        let runner = Runner::new_with_time_model(RandomScheduler::new(10), ManualClock::default(), Config::new());
        runner.run(|| {
            let counts = Arc::new(CountWake::default());
            let waker = Waker::from(counts.clone());
            let mut sleep = std::pin::pin!(async_sleep(Duration::from_millis(10)));
            assert!(sleep
                .as_mut()
                .poll(&mut std::task::Context::from_waker(&waker))
                .is_pending());
            advance(Duration::from_millis(20));
            assert_eq!(counts.0.load(Ordering::SeqCst), 1);
        });
    }
}

/// Destructors that sleep, or poll a `Sleep`, when the execution ends.
mod teardown {
    use super::*;
    use futures::FutureExt;
    use test_log::test;

    struct SleepOnDrop;

    impl Drop for SleepOnDrop {
        fn drop(&mut self) {
            thread::sleep(Duration::from_millis(1));
        }
    }

    struct PollSleepOnDrop;

    // During teardown the clock no longer moves, so a `Sleep` completes after a scheduling point, as `thread::sleep`
    // does there.
    impl Drop for PollSleepOnDrop {
        fn drop(&mut self) {
            assert!(async_sleep(Duration::from_millis(1)).now_or_never().is_some());
        }
    }

    // The detached task is still waiting when main returns, so its future is dropped during cleanup.
    #[test]
    fn sleep_in_the_destructor_of_a_detached_task() {
        shuttle::check_random(
            || {
                drop(future::spawn(async {
                    let _guard = SleepOnDrop;
                    futures::future::pending::<()>().await;
                }));
                future::block_on(future::yield_now());
            },
            10,
        );
    }

    #[test]
    fn poll_a_sleep_in_the_destructor_of_a_detached_task() {
        shuttle::check_random(
            || {
                drop(future::spawn(async {
                    let _guard = PollSleepOnDrop;
                    futures::future::pending::<()>().await;
                }));
                future::block_on(future::yield_now());
            },
            10,
        );
    }

    shuttle::lazy_static! {
        static ref SLEEPS_ON_DROP: SleepOnDrop = SleepOnDrop;
    }

    // Shuttle drops statics at the end of each execution.
    #[test]
    fn sleep_in_the_destructor_of_a_static() {
        shuttle::check_random(
            || {
                let _ = &*SLEEPS_ON_DROP;
            },
            10,
        );
    }
}

/// Durations too long to represent, as in "sleep forever" or "no timeout".
mod overflow {
    use super::*;
    use shuttle::MaxSteps;
    use test_log::test;

    const THIRTY_YEARS: Duration = Duration::from_secs(86400 * 365 * 30);

    fn run_stepped(iterations: usize, f: impl Fn() + Send + Sync + 'static) {
        let time_model = ConstantSteppedTimeModel::new(std::time::Duration::from_micros(10));
        Runner::new_with_time_model(RandomScheduler::new(iterations), time_model, Config::new()).run(f);
    }

    #[test]
    fn sleep_for_duration_max() {
        run_stepped(10, || {
            let start = Instant::now();
            thread::sleep(Duration::MAX);
            assert!(start.elapsed() >= THIRTY_YEARS);
            let _ = Instant::now() + Duration::from_millis(1);
        });
    }

    #[test]
    fn the_clock_keeps_room_after_a_sleeper_wakes_at_duration_max() {
        shuttle::check_random(
            || {
                thread::spawn(|| thread::sleep(Duration::MAX)).join().unwrap();
                let _ = Instant::now() + Duration::from_secs(3600);
            },
            10,
        );
    }

    // Each sleep moves the clock 30 years, but still has a scheduling point.
    #[test]
    #[should_panic(expected = "exceeded max_steps bound")]
    fn sleeping_forever_in_a_loop_hits_max_steps() {
        let mut config = Config::new();
        config.max_steps = MaxSteps::FailAfter(1000);
        Runner::new(RandomScheduler::new(1), config).run(|| loop {
            thread::sleep(Duration::MAX);
        });
    }
}

/// `Instant` behaves like `std::time::Instant` and tokio's.
mod instant {
    use super::*;
    use std::collections::HashSet;
    use test_log::test;

    #[test]
    fn is_hashable() {
        shuttle::check_random(
            || {
                let start = Instant::now();
                thread::sleep(Duration::from_millis(1));
                let instants: HashSet<Instant> = [start, Instant::now(), start].into_iter().collect();
                assert_eq!(instants.len(), 2);
            },
            1,
        );
    }

    #[test]
    fn subtracting_a_later_instant_saturates_to_zero() {
        shuttle::check_random(
            || {
                let deadline = Instant::now() + Duration::from_millis(1);
                thread::sleep(Duration::from_millis(2));
                let now = Instant::now();
                assert_eq!(deadline - now, Duration::ZERO);
                assert_eq!(deadline.duration_since(now), Duration::ZERO);
                assert_eq!(deadline.saturating_duration_since(now), Duration::ZERO);
                assert_eq!(deadline.checked_duration_since(now), None);
                assert_eq!(now - deadline, Duration::from_millis(1));
            },
            1,
        );
    }

    // The "start out expired" idiom: the clock doesn't start at zero, so there is room before the start.
    #[test]
    fn instants_before_the_start_of_the_execution() {
        shuttle::check_random(
            || {
                let ttl = Duration::from_secs(3600);
                let last_refresh = Instant::now() - ttl;
                assert_eq!(last_refresh.elapsed(), ttl);
                assert_eq!(Instant::now().checked_sub(ttl), Some(last_refresh));
            },
            1,
        );
    }

    #[test]
    fn elapsed_of_a_future_instant_is_zero() {
        shuttle::check_random(
            || assert_eq!((Instant::now() + Duration::from_secs(1)).elapsed(), Duration::ZERO),
            1,
        );
    }

    #[test]
    #[should_panic(expected = "overflow when subtracting duration from instant")]
    fn subtracting_too_long_a_duration_panics_as_in_std() {
        shuttle::check_random(
            || {
                let _ = Instant::now() - Duration::MAX;
            },
            1,
        );
    }

    #[test]
    #[should_panic(expected = "overflow when adding duration to instant")]
    fn adding_too_long_a_duration_panics_as_in_std() {
        shuttle::check_random(
            || {
                let _ = Instant::now() + Duration::MAX;
            },
            1,
        );
    }
}

/// `Runner<S>` has one type parameter, whatever the time model.
mod runner {
    use super::*;
    use test_log::test;

    struct Harness {
        runner: Runner<RandomScheduler>,
    }

    fn stepped() -> Runner<RandomScheduler> {
        let time_model = ConstantSteppedTimeModel::new(std::time::Duration::from_millis(1));
        Runner::new_with_time_model(RandomScheduler::new(1), time_model, Config::new())
    }

    #[test]
    fn runners_with_different_time_models_have_the_same_type() {
        for harness in [
            Harness { runner: stepped() },
            Harness {
                runner: Runner::new(RandomScheduler::new(1), Config::new()),
            },
        ] {
            assert_eq!(harness.runner.run(thread::yield_now), 1);
        }
    }

    /// The clock moves at the scheduling points of async tasks too, not only at those of threads.
    #[test]
    fn async_tasks_move_the_clock() {
        stepped().run(|| {
            future::block_on(async {
                let child = future::spawn(async {
                    for _ in 0..10 {
                        future::yield_now().await;
                    }
                });
                let start = Instant::now();
                child.await.unwrap();
                // At least one step of 1ms at each of the child's ten scheduling points.
                assert!(start.elapsed() >= Duration::from_millis(10), "{:?}", start.elapsed());
            })
        });
    }
}

/// Failures found under a custom time model replay under the same model.
mod replay {
    use super::*;
    use shuttle::{replay_from_file_with_time_model, replay_with_time_model, FailurePersistence};
    use std::any::Any;
    use std::panic;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicBool;
    use test_log::test;

    fn time_model() -> ConstantSteppedTimeModel {
        ConstantSteppedTimeModel::new(std::time::Duration::from_millis(10))
    }

    // Fails when the sleeper wakes up before main is done yielding, which depends on the time model.
    fn sleeper_wakes_before_main_is_done() {
        let flag = Arc::new(AtomicBool::new(false));
        let child = {
            let flag = flag.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(100));
                flag.store(true, Ordering::SeqCst);
            })
        };
        for _ in 0..50 {
            thread::yield_now();
        }
        assert!(!flag.load(Ordering::SeqCst), "the sleeper woke up first");
        child.join().unwrap();
    }

    fn panic_message(payload: Box<dyn Any + Send>) -> String {
        match payload.downcast::<String>() {
            Ok(message) => *message,
            Err(payload) => payload.downcast::<&str>().map(|m| m.to_string()).unwrap_or_default(),
        }
    }

    /// Runs the test until it fails, and returns the file its failing schedule was saved to.
    fn failing_schedule(dir: &Path) -> PathBuf {
        let dir_inner = dir.to_path_buf();
        let result = panic::catch_unwind(move || {
            let mut config = Config::new();
            config.failure_persistence = FailurePersistence::File(Some(dir_inner));
            Runner::new_with_time_model(RandomScheduler::new(100), time_model(), config)
                .run(sleeper_wakes_before_main_is_done);
        });
        assert_eq!(
            panic_message(result.expect_err("test should fail")),
            "the sleeper woke up first"
        );
        dir.join("schedule000.txt")
    }

    #[test]
    fn replay_a_schedule() {
        let dir = tempfile::tempdir().expect("could not create tempdir");
        let schedule = std::fs::read_to_string(failing_schedule(dir.path())).unwrap();
        let replayed =
            panic::catch_unwind(|| replay_with_time_model(sleeper_wakes_before_main_is_done, &schedule, time_model()));
        assert_eq!(
            panic_message(replayed.expect_err("replay should fail")),
            "the sleeper woke up first"
        );
    }

    #[test]
    fn replay_a_schedule_from_a_file() {
        let dir = tempfile::tempdir().expect("could not create tempdir");
        let path = failing_schedule(dir.path());
        let replayed = panic::catch_unwind(|| {
            replay_from_file_with_time_model(sleeper_wakes_before_main_is_done, path, time_model())
        });
        assert_eq!(
            panic_message(replayed.expect_err("replay should fail")),
            "the sleeper woke up first"
        );
    }
}

/// `FrozenTimeModel`: the clock only moves when no task can run, or on `advance`.
mod frozen {
    use super::*;
    use shuttle::time::frozen::FrozenTimeModel;
    use test_log::test;

    fn run_frozen(scheduler: impl shuttle::scheduler::Scheduler + 'static, f: impl Fn() + Send + Sync + 'static) {
        Runner::new_with_time_model(scheduler, FrozenTimeModel::new(), Config::new()).run(f);
    }

    #[test]
    fn sleep_moves_the_clock_by_exactly_its_duration() {
        run_frozen(RandomScheduler::new(10), || {
            let start = Instant::now();
            thread::sleep(Duration::from_secs(1));
            assert_eq!(start.elapsed(), Duration::from_secs(1));
        });
    }

    #[test]
    fn the_clock_does_not_move_at_scheduling_points() {
        run_frozen(RandomScheduler::new(10), || {
            let start = Instant::now();
            let child = thread::spawn(|| {
                for _ in 0..10 {
                    thread::yield_now();
                }
            });
            for _ in 0..10 {
                thread::yield_now();
            }
            child.join().unwrap();
            assert_eq!(Instant::now(), start);
        });
    }

    #[test]
    fn sleepers_wake_in_deadline_order() {
        run_frozen(DfsScheduler::new(None, false), || {
            let order = Arc::new(std::sync::Mutex::new(Vec::new()));
            let sleepers: Vec<_> = [30, 10, 20]
                .into_iter()
                .map(|ms| {
                    let order = order.clone();
                    thread::spawn(move || {
                        thread::sleep(Duration::from_millis(ms));
                        order.lock().unwrap().push(ms);
                    })
                })
                .collect();
            for sleeper in sleepers {
                sleeper.join().unwrap();
            }
            assert_eq!(*order.lock().unwrap(), [10, 20, 30]);
        });
    }
}

/// The default time model keeps how Shuttle behaved before it modelled time: `thread::sleep` is a single scheduling
/// point, and the clock moves forward to its deadline once the thread continues.
mod default_model {
    use super::*;
    use shuttle::sync::atomic::AtomicBool;
    use shuttle::sync::Mutex;
    use std::panic;
    use test_log::test;

    /// The number of executions DFS explores for a child that sleeps for `sleep` and then writes, while main reads twice.
    fn executions(sleep: Duration) -> usize {
        Runner::new(DfsScheduler::new(None, false), Config::new()).run(move || {
            let lock = Arc::new(Mutex::new(0));
            let child = {
                let lock = lock.clone();
                thread::spawn(move || {
                    thread::sleep(sleep);
                    *lock.lock().unwrap() = 1;
                })
            };
            let _ = *lock.lock().unwrap();
            let _ = *lock.lock().unwrap();
            child.join().unwrap();
        })
    }

    #[test]
    fn sleeping_explores_like_a_context_switch() {
        let switch = executions(Duration::ZERO);
        assert_eq!(executions(Duration::from_millis(1)), switch);
        assert_eq!(executions(Duration::from_secs(3600)), switch);
    }

    #[test]
    fn finds_a_race_behind_a_sleep() {
        let result = panic::catch_unwind(|| {
            shuttle::check_dfs(
                || {
                    let lock = Arc::new(Mutex::new(0));
                    {
                        let lock = lock.clone();
                        thread::spawn(move || {
                            thread::sleep(Duration::from_millis(1));
                            *lock.lock().unwrap() = 1;
                        });
                    }
                    let a = *lock.lock().unwrap();
                    let b = *lock.lock().unwrap();
                    assert_eq!(a, b, "the sleeper wrote between the reads");
                },
                None,
            )
        });
        assert!(result.is_err());
    }

    #[test]
    fn spinning_until_a_sleeper_wakes_up_finishes() {
        shuttle::check_random(
            || {
                let flag = Arc::new(AtomicBool::new(false));
                {
                    let flag = flag.clone();
                    thread::spawn(move || {
                        thread::sleep(Duration::from_millis(10));
                        flag.store(true, Ordering::SeqCst);
                    });
                }
                while !flag.load(Ordering::SeqCst) {
                    thread::yield_now();
                }
            },
            100,
        );
    }

    #[test]
    fn a_sleeper_continues_at_or_after_its_deadline() {
        shuttle::check_random(
            || {
                let start = Instant::now();
                let sleepers: Vec<_> = [30, 10, 20]
                    .into_iter()
                    .map(|ms| {
                        thread::spawn(move || {
                            thread::sleep(Duration::from_millis(ms));
                            assert!(start.elapsed() >= Duration::from_millis(ms));
                        })
                    })
                    .collect();
                for sleeper in sleepers {
                    sleeper.join().unwrap();
                }
                assert!(start.elapsed() >= Duration::from_millis(30));
            },
            100,
        );
        shuttle::check_random(
            || {
                let start = Instant::now();
                thread::sleep(Duration::from_secs(1));
                assert_eq!(start.elapsed(), Duration::from_secs(1));
            },
            1,
        );
    }

    // A thread that sleeps past an async sleeper's deadline moves the clock past it, which fires its timer.
    #[test]
    fn a_thread_sleep_fires_the_timers_it_passes() {
        shuttle::check_random(
            || {
                let sleeper = future::spawn(async_sleep(Duration::from_millis(10)));
                thread::sleep(Duration::from_millis(20));
                future::block_on(sleeper).unwrap();
            },
            10,
        );
    }
}

/// `pause` stops a stepped clock at scheduling points until `resume`, and a new execution starts unpaused.
#[test]
fn pause_stops_a_stepped_clock_until_resume() {
    let time_model = ConstantSteppedTimeModel::new(Duration::from_millis(1));
    let runner = Runner::new_with_time_model(RandomScheduler::new(3), time_model, Config::new());
    runner.run(|| {
        let start = Instant::now();
        thread::yield_now();
        assert!(start.elapsed() > Duration::ZERO, "a new execution starts unpaused");
        shuttle::time::pause();
        let paused = Instant::now();
        for _ in 0..10 {
            thread::yield_now();
        }
        assert_eq!(paused.elapsed(), Duration::ZERO);
        shuttle::time::advance(Duration::from_secs(1));
        assert_eq!(paused.elapsed(), Duration::from_secs(1));
        shuttle::time::resume();
        let resumed = Instant::now();
        thread::yield_now();
        assert!(resumed.elapsed() > Duration::ZERO);
    });
}

/// The randomly stepped time model.
mod randomly_stepped {
    use super::*;
    use shuttle::scheduler::{ReplayScheduler, Scheduler};
    use shuttle::time::randomly_stepped::{RandomlySteppedConfig, RandomlySteppedTimeModel};
    use shuttle::{replay_from_file_with_time_model, FailurePersistence};
    use std::any::Any;
    use std::future::Future;
    use std::panic;
    use std::sync::Mutex as StdMutex;
    use std::task::{Context, Wake, Waker};
    use test_log::test;

    fn model(advance_bound: std::ops::RangeInclusive<Duration>, overshoot: Duration) -> RandomlySteppedTimeModel {
        RandomlySteppedTimeModel::new(RandomlySteppedConfig {
            advance_bound,
            overshoot,
            ..Default::default()
        })
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Sleepers never wake before their deadline, while main keeps a task runnable so that the clock moves by random
    /// advances rather than by fast-forwarding. (A woken sleeper may run after one with a later deadline, so the order
    /// in which timers fire is checked by the wakers in the next test.)
    #[test]
    fn timers_fire_in_deadline_order_and_never_early() {
        for overshoot in [Duration::ZERO, ms(7)] {
            let runner = Runner::new_with_time_model(
                RandomScheduler::new(50),
                model(Duration::from_micros(100)..=ms(20), overshoot),
                Config::new(),
            );
            runner.run(move || {
                let woken = Arc::new(StdMutex::new(Vec::new()));
                let start = Instant::now();
                // Deadlines 10ms apart, so that with ε < 10ms no two of them can fire at the same advance.
                let sleepers: Vec<_> = [50u64, 10, 40, 20, 30]
                    .into_iter()
                    .map(|d| {
                        let woken = woken.clone();
                        thread::spawn(move || {
                            let deadline = start + ms(d);
                            future::block_on(shuttle::time::async_sleep_until(deadline));
                            let now = Instant::now();
                            assert!(now >= deadline, "woke at {now:?} before deadline {deadline:?}");
                            woken.lock().unwrap().push(d);
                        })
                    })
                    .collect();
                while woken.lock().unwrap().len() < 5 {
                    thread::yield_now();
                }
                for s in sleepers {
                    s.join().unwrap();
                }
            });
        }
    }

    /// Records the clock when it is woken, which happens right after the advance that fired the timer.
    struct ClockWaker(StdMutex<Vec<Instant>>);

    impl Wake for ClockWaker {
        fn wake(self: Arc<Self>) {
            self.0.lock().unwrap().push(Instant::now());
        }
    }

    /// When a timer fires, the clock is no more than ε past its deadline, and timers fire in deadline order.
    #[test]
    fn clock_never_passes_the_first_deadline_by_more_than_the_overshoot() {
        for (bound, overshoot) in [
            (ms(30), Duration::ZERO),
            (ms(30), ms(5)),
            (Duration::from_micros(50), ms(1)),
        ] {
            let runner =
                Runner::new_with_time_model(RandomScheduler::new(20), model(bound..=bound, overshoot), Config::new());
            runner.run(move || {
                let start = Instant::now();
                let deadlines: Vec<Instant> = [3u64, 17, 18, 40, 41, 100].iter().map(|d| start + ms(*d)).collect();
                let wakers: Vec<Arc<ClockWaker>> = deadlines
                    .iter()
                    .map(|_| Arc::new(ClockWaker(StdMutex::new(vec![]))))
                    .collect();
                let mut sleeps: Vec<_> = deadlines
                    .iter()
                    .map(|d| Box::pin(shuttle::time::async_sleep_until(*d)))
                    .collect();
                for (sleep, waker) in sleeps.iter_mut().zip(&wakers) {
                    let waker = Waker::from(waker.clone());
                    assert!(sleep.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());
                }
                while Instant::now() < start + ms(101) {
                    thread::yield_now();
                }
                let fired: Vec<Instant> = wakers.iter().map(|w| w.0.lock().unwrap()[0]).collect();
                for (deadline, at) in deadlines.iter().zip(&fired) {
                    assert!(
                        *at >= *deadline && *at - *deadline <= overshoot,
                        "fired at {at:?} for {deadline:?}"
                    );
                }
                assert!(fired.windows(2).all(|w| w[0] <= w[1]), "fired out of order: {fired:?}");
                drop(sleeps);
            });
        }
    }

    /// Tasks spawned in a loop with a timeout a fixed time after each iteration, so their deadlines are staggered
    /// (here by 1ms, standing in for the work of an iteration). Once every task is waiting, the clock jumps to the
    /// first deadline. Without an overshoot, only that timer fires, and its task runs before the next deadline is
    /// reached (E = 50µs is far below the stagger), so the tasks always wake in the order of the loop. With ε = 5ms,
    /// the jump can fire several timers at once, and the scheduler then picks among their tasks.
    #[test]
    fn overshoot_lets_staggered_timers_wake_out_of_order() {
        for (overshoot, expect_reordered) in [(Duration::ZERO, false), (ms(5), true)] {
            let reordered = Arc::new(AtomicUsize::new(0));
            let reordered_inner = reordered.clone();
            let runner = Runner::new_with_time_model(
                RandomScheduler::new(100),
                model(Duration::from_micros(50)..=Duration::from_micros(50), overshoot),
                Config::new(),
            );
            runner.run(move || {
                let start = Instant::now();
                let woken = Arc::new(StdMutex::new(Vec::new()));
                let tasks: Vec<_> = (0..4u64)
                    .map(|i| {
                        let deadline = start + Duration::from_secs(1) + ms(i);
                        let woken = woken.clone();
                        thread::spawn(move || {
                            future::block_on(shuttle::time::async_sleep_until(deadline));
                            woken.lock().unwrap().push(i);
                        })
                    })
                    .collect();
                for t in tasks {
                    t.join().unwrap();
                }
                if *woken.lock().unwrap() != [0, 1, 2, 3] {
                    reordered_inner.fetch_add(1, Ordering::SeqCst);
                }
            });
            let reordered = reordered.load(Ordering::SeqCst);
            assert_eq!(
                reordered > 0,
                expect_reordered,
                "overshoot {overshoot:?}: {reordered} of 100 executions woke out of order"
            );
        }
    }

    /// The test program for the replay tests: what each task observes, in order.
    fn observed_program(log: Arc<StdMutex<Vec<(usize, Duration)>>>) {
        let start = Instant::now();
        let handles: Vec<_> = (0..3)
            .map(|i| {
                let log = log.clone();
                thread::spawn(move || {
                    for j in 0..5u64 {
                        future::block_on(async_sleep(ms(10 * (i as u64 + 1) + j)));
                        log.lock().unwrap().push((i, Instant::now() - start));
                        thread::yield_now();
                    }
                })
            })
            .collect();
        for _ in 0..20 {
            log.lock().unwrap().push((9, Instant::now() - start));
            thread::yield_now();
        }
        for h in handles {
            h.join().unwrap();
        }
    }

    fn observe<S: Scheduler + 'static>(
        scheduler: S,
        time_model: impl shuttle::time::TimeModel + 'static,
    ) -> Vec<(usize, Duration)> {
        let all = Arc::new(StdMutex::new(Vec::new()));
        let all_inner = all.clone();
        Runner::new_with_time_model(scheduler, time_model, Config::new()).run(move || {
            let log = Arc::new(StdMutex::new(Vec::new()));
            observed_program(log.clone());
            all_inner.lock().unwrap().extend(log.lock().unwrap().drain(..));
        });
        let result = all.lock().unwrap().clone();
        result
    }

    /// The same seed gives the same execution, clock and all, and different seeds give different advance bounds.
    #[test]
    fn executions_replay_from_their_seed() {
        for seed in [7u64, 8, 9] {
            let a = observe(
                RandomScheduler::new_from_seed(seed, 3),
                model(Duration::from_micros(10)..=ms(30), Duration::ZERO),
            );
            let b = observe(
                RandomScheduler::new_from_seed(seed, 3),
                model(Duration::from_micros(10)..=ms(30), Duration::ZERO),
            );
            assert_eq!(a, b, "seed {seed}");
        }
    }

    /// The clock never goes back, and each scheduling decision moves it forward by at least 1ns and at most E. A lone
    /// thread's `yield_now` is one decision.
    #[test]
    fn each_decision_advances_the_clock_by_at_most_the_advance_bound() {
        let bound = Duration::from_micros(40);
        let deltas = Arc::new(StdMutex::new(Vec::new()));
        let deltas_inner = deltas.clone();
        let runner = Runner::new_with_time_model(
            RandomScheduler::new(10),
            model(bound..=bound, Duration::ZERO),
            Config::new(),
        );
        runner.run(move || {
            let mut last = Instant::now();
            for _ in 0..200 {
                thread::yield_now();
                let now = Instant::now();
                assert!(now > last, "the clock didn't move forward: {last:?} then {now:?}");
                deltas_inner.lock().unwrap().push(now - last);
                last = now;
            }
        });
        let deltas = deltas.lock().unwrap();
        assert!(
            deltas.iter().all(|d| *d <= bound),
            "an advance exceeded E: {:?}",
            deltas.iter().max()
        );
        // The advances are random, not a fixed step.
        assert!(deltas.iter().any(|d| *d != deltas[0]));
    }

    /// Fails when the sleeper wakes up before main is done yielding, which depends on E.
    fn sleeper_wakes_before_main_is_done() {
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let child = {
            let flag = flag.clone();
            thread::spawn(move || {
                thread::sleep(ms(100));
                flag.store(true, Ordering::SeqCst);
            })
        };
        for _ in 0..50 {
            thread::yield_now();
        }
        assert!(!flag.load(Ordering::SeqCst), "the sleeper woke up first");
        child.join().unwrap();
    }

    fn panic_message(payload: Box<dyn Any + Send>) -> String {
        match payload.downcast::<String>() {
            Ok(message) => *message,
            Err(payload) => payload.downcast::<&str>().map(|m| m.to_string()).unwrap_or_default(),
        }
    }

    fn failure_model() -> RandomlySteppedTimeModel {
        // About half the executions advance fast enough for the sleeper to win.
        model(ms(1)..=ms(10), Duration::ZERO)
    }

    #[test]
    fn a_failing_execution_replays_from_its_schedule_file() {
        let dir = tempfile::tempdir().unwrap();
        let dir_inner = dir.path().to_path_buf();
        let result = panic::catch_unwind(move || {
            let mut config = Config::new();
            config.failure_persistence = FailurePersistence::File(Some(dir_inner));
            Runner::new_with_time_model(RandomScheduler::new(200), failure_model(), config)
                .run(sleeper_wakes_before_main_is_done);
        });
        assert_eq!(
            panic_message(result.expect_err("test should fail")),
            "the sleeper woke up first"
        );
        let path = dir.path().join("schedule000.txt");
        for _ in 0..3 {
            let path = path.clone();
            let replayed = panic::catch_unwind(move || {
                replay_from_file_with_time_model(sleeper_wakes_before_main_is_done, path, failure_model())
            });
            assert_eq!(
                panic_message(replayed.expect_err("replay should fail")),
                "the sleeper woke up first"
            );
        }
        // The schedule replays with the ReplayScheduler too, which is what `replay_from_file` uses.
        let schedule = std::fs::read_to_string(&path).unwrap();
        let replayed = panic::catch_unwind(move || {
            Runner::new_with_time_model(
                ReplayScheduler::new_from_encoded(&schedule),
                failure_model(),
                Config::new(),
            )
            .run(sleeper_wakes_before_main_is_done);
        });
        assert_eq!(
            panic_message(replayed.expect_err("replay should fail")),
            "the sleeper woke up first"
        );
    }

    /// A failing execution found from a seed fails again from that seed alone.
    #[test]
    fn a_failing_execution_replays_from_its_seed() {
        let failing = (0..200u64)
            .find(|seed| {
                panic::catch_unwind(|| {
                    let mut config = Config::new();
                    config.failure_persistence = FailurePersistence::None;
                    Runner::new_with_time_model(RandomScheduler::new_from_seed(*seed, 1), failure_model(), config)
                        .run(sleeper_wakes_before_main_is_done);
                })
                .is_err()
            })
            .expect("some seed should fail");
        for _ in 0..3 {
            let replayed = panic::catch_unwind(|| {
                let mut config = Config::new();
                config.failure_persistence = FailurePersistence::None;
                Runner::new_with_time_model(RandomScheduler::new_from_seed(failing, 1), failure_model(), config)
                    .run(sleeper_wakes_before_main_is_done);
            });
            assert!(replayed.is_err(), "seed {failing} should fail again");
        }
    }

    /// A workload that is stuck behind a periodic timer ends in a deadlock report once the clock reaches its bound.
    #[test]
    fn stuck_workload_with_a_periodic_timer_reports_a_deadlock() {
        let result = panic::catch_unwind(|| {
            let mut config = Config::new();
            config.failure_persistence = FailurePersistence::None;
            let time_model = RandomlySteppedTimeModel::new(RandomlySteppedConfig {
                advance_bound: ms(1)..=ms(1),
                overshoot: Duration::ZERO,
                max_virtual_time: Duration::from_secs(60),
            });
            Runner::new_with_time_model(RandomScheduler::new(1), time_model, config).run(|| {
                let (tx, rx) = shuttle::sync::mpsc::channel::<()>();
                let _heartbeat = future::spawn(async {
                    loop {
                        async_sleep(Duration::from_secs(1)).await;
                    }
                });
                rx.recv().unwrap(); // nobody ever sends
                drop(tx);
            });
        });
        let message = panic_message(result.expect_err("a stuck workload should fail"));
        assert!(message.contains("deadlock"), "{message}");
    }

    /// Without timers, the clock still moves under a spin loop, so that a loop waiting for a `now + X` deadline ends.
    #[test]
    fn deadline_loops_terminate_when_the_clock_moves() {
        let runner = Runner::new_with_time_model(
            RandomScheduler::new(20),
            model(Duration::from_micros(1)..=ms(1), Duration::ZERO),
            Config::new(),
        );
        runner.run(|| {
            let deadline = Instant::now() + ms(50);
            let mut spins = 0u64;
            while Instant::now() < deadline {
                thread::yield_now();
                spins += 1;
            }
            assert!(spins > 0);
        });
    }

    /// The clock moves at the scheduling points of async tasks too, not only at those of threads.
    #[test]
    fn async_tasks_move_the_clock() {
        let runner = Runner::new_with_time_model(
            RandomScheduler::new(10),
            model(ms(10)..=ms(10), Duration::ZERO),
            Config::new(),
        );
        runner.run(|| {
            future::block_on(async {
                let child = future::spawn(async {
                    for _ in 0..10 {
                        future::yield_now().await;
                    }
                });
                let start = Instant::now();
                child.await.unwrap();
                // Ten scheduling points of the child, each advancing the clock by up to 10ms, and on average 5ms.
                assert!(start.elapsed() > ms(5), "{:?}", start.elapsed());
            })
        });
    }

    /// While the clock is paused, scheduling decisions don't move it, but the clock still jumps to the next deadline
    /// when no task can run.
    #[test]
    fn a_paused_clock_moves_only_to_deadlines() {
        let runner = Runner::new_with_time_model(
            RandomScheduler::new(10),
            model(ms(1)..=ms(1), Duration::ZERO),
            Config::new(),
        );
        runner.run(|| {
            shuttle::time::pause();
            let start = Instant::now();
            for _ in 0..10 {
                thread::yield_now();
            }
            assert_eq!(Instant::now(), start);
            thread::sleep(ms(50));
            assert!(Instant::now() >= start + ms(50));
            shuttle::time::resume();
            let resumed = Instant::now();
            thread::yield_now();
            assert!(resumed.elapsed() > Duration::ZERO);
        });
    }

    #[test]
    #[should_panic(expected = "start above zero")]
    fn zero_lower_advance_bound_is_rejected() {
        model(Duration::ZERO..=ms(1), Duration::ZERO);
    }

    /// A `ShuttleConfig` that runs the randomly stepped model with E drawn from `advance_bound` (in seconds), as
    /// `time_model = "randomly_stepped"` and `[time_model_args]` in a `shuttle.toml` would.
    fn shuttle_config(advance_bound: (&str, &str), overshoot: &str) -> shuttle::ShuttleConfig {
        let mut config = shuttle::ShuttleConfig::default();
        config.time_model = shuttle::TimeModelKind::RandomlyStepped;
        for (key, value) in [
            ("advance_bound_min_secs", advance_bound.0),
            ("advance_bound_max_secs", advance_bound.1),
            ("overshoot_secs", overshoot),
        ] {
            config.time_model_args.insert(key.into(), value.into());
        }
        config
    }

    /// The model reads E from the time model arguments: with E fixed at 40 µs, every decision moves the clock forward
    /// by at most 40 µs.
    #[test]
    fn builds_from_the_shuttle_config() {
        let bound = Duration::from_micros(40);
        let deltas = Arc::new(StdMutex::new(Vec::new()));
        let deltas_inner = deltas.clone();
        shuttle_config(("0.00004", "0.00004"), "0")
            .build_runner(RandomScheduler::new(10))
            .run(move || {
                let mut last = Instant::now();
                for _ in 0..200 {
                    thread::yield_now();
                    let now = Instant::now();
                    assert!(now > last, "the clock didn't move forward: {last:?} then {now:?}");
                    deltas_inner.lock().unwrap().push(now - last);
                    last = now;
                }
            });
        let deltas = deltas.lock().unwrap();
        assert!(
            deltas.iter().all(|d| *d <= bound),
            "an advance exceeded E: {:?}",
            deltas.iter().max()
        );
    }

    /// Time model arguments that aren't set keep their defaults.
    #[test]
    fn builds_from_a_shuttle_config_without_arguments() {
        let mut config = shuttle::ShuttleConfig::default();
        config.time_model = shuttle::TimeModelKind::RandomlyStepped;
        config.build_runner(RandomScheduler::new(10)).run(|| {
            let start = Instant::now();
            thread::yield_now();
            assert!(Instant::now() > start);
        });
    }

    /// A failure that `check` finds under a configured model replays from its schedule file through the `trace_file`
    /// key, under the same configuration.
    #[test]
    fn a_failure_found_by_check_replays_through_the_config() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = shuttle_config(("0.001", "0.01"), "0");
        config.scheduler = shuttle::SchedulerKind::Random;
        config.runner.failure_persistence = FailurePersistence::File(Some(dir.path().to_path_buf()));
        let check_config = config.clone();
        let result = panic::catch_unwind(move || {
            shuttle::check_with_config(sleeper_wakes_before_main_is_done, check_config, 0, 200)
        });
        assert_eq!(
            panic_message(result.expect_err("test should fail")),
            "the sleeper woke up first"
        );
        config.trace_file = Some(dir.path().join("schedule000.txt"));
        for _ in 0..3 {
            let replay_config = config.clone();
            let replayed = panic::catch_unwind(move || {
                shuttle::check_with_config(sleeper_wakes_before_main_is_done, replay_config, 0, 1)
            });
            assert_eq!(
                panic_message(replayed.expect_err("replay should fail")),
                "the sleeper woke up first"
            );
        }
    }
}
