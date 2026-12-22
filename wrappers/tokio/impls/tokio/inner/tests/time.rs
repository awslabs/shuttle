use shuttle_tokio_impl_inner::time::{clear_triggers, sleep, sleep_until, Duration, Instant};
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll};
use test_log::test;

/// Spawns a task that sleeps and then panics, and waits for it when `join` is set. Under the default time model, the
/// clock moves to the sleep's deadline once no task can run.
fn sleep_test(duration: Duration, join: bool) {
    shuttle::check_dfs(
        move || {
            shuttle::future::block_on(async move {
                let jh = shuttle::future::spawn(async move {
                    sleep(duration).await;
                    panic!();
                });
                if join {
                    jh.await.unwrap();
                }
            });
        },
        None,
    );
}

/// Spawns a task that sleeps until `offset` after the start of the execution and then panics, and waits for it.
/// `Instant::now()` reads the execution's clock, so the deadline is computed inside the execution.
fn sleep_until_test(offset: Duration) {
    shuttle::check_dfs(
        move || {
            shuttle::future::block_on(async move {
                let deadline = Instant::now() + offset;
                let jh = shuttle::future::spawn(async move {
                    sleep_until(deadline).await;
                    panic!();
                });
                jh.await.unwrap();
            });
        },
        None,
    );
}

#[test]
#[should_panic(expected = "explicit panic")]
fn sleep_panic() {
    sleep_test(Duration::from_secs(10_0000), true);
}

// The execution ends when its main task does. The sleeper's deadline is never reached before then, since the clock
// only moves to it once no task can run.
#[test]
fn sleep_forever() {
    sleep_test(Duration::MAX, false);
}

#[test]
#[should_panic(expected = "explicit panic")]
fn sleep_until_panic() {
    sleep_until_test(Duration::from_micros(500));
}

fn poll_once<F: Future>(future: std::pin::Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(std::task::Waker::noop()))
}

// Test that `deadline`, `is_elapsed` and `reset` work as expected. As in tokio, a sleep is elapsed only once it has
// been polled or reset.
#[test]
fn sleep_reset() {
    shuttle::check_dfs(
        || {
            let old_deadline = Instant::now() - Duration::from_secs(5);
            let mut sleep = pin!(sleep_until(old_deadline));
            assert_eq!(sleep.deadline(), old_deadline);
            assert!(!sleep.is_elapsed());
            assert!(poll_once(sleep.as_mut()).is_ready());
            assert!(sleep.is_elapsed());

            let new_deadline = Instant::now() + Duration::from_secs(100);
            sleep.as_mut().reset(new_deadline);
            assert_eq!(sleep.deadline(), new_deadline);
            assert!(!sleep.is_elapsed());
            assert!(poll_once(sleep.as_mut()).is_pending());
        },
        None,
    );
}

mod timeout_tests {
    use super::*;
    use futures::future::join_all;
    use shuttle::current::{me, set_label_for_task, Labels};
    use shuttle::future;
    use shuttle_tokio_impl_inner::sync::Mutex;
    use shuttle_tokio_impl_inner::time::{timeout, trigger_timeouts};
    use std::sync::Arc;
    use test_log::test;

    #[derive(Clone, Debug)]
    struct Label(usize);

    // Create an instance of the Dining Philosophers problem with `count` philosophers.
    // The i'th philosopher grabs forks i and i+1 (modulo count).
    // With `use_timeouts` unset, the philosophers lock the forks without a timeout.
    async fn dining_philosophers(count: usize, trigger: bool, use_timeouts: bool) {
        clear_triggers();
        let forks = (0..count).map(|_| Arc::new(Mutex::new(0))).collect::<Vec<_>>();

        let mut handles = Vec::new();
        for i in 0..count {
            let left_fork = forks[i].clone();
            let right_fork = forks[(i + 1) % count].clone();
            let h = future::spawn(async move {
                _ = set_label_for_task(me(), Label(i));
                if use_timeouts {
                    let l = timeout(Duration::from_secs(1), left_fork.lock()).await;
                    let r = timeout(Duration::from_secs(1), right_fork.lock()).await;
                    l.is_err() || r.is_err()
                } else {
                    let _l = left_fork.lock().await;
                    let _r = right_fork.lock().await;
                    false
                }
            });
            handles.push(h);
        }

        if trigger {
            // Trigger timeout on the middle philosopher
            trigger_timeouts(move |labels: &Labels| labels.get::<Label>().expect("task label not set").0 == count / 2);
        }

        let _ = join_all(handles).await;
    }

    #[test]
    fn dining_philosophers_no_deadlock() {
        shuttle::check_random(
            || {
                shuttle::future::block_on(async move {
                    dining_philosophers(5, true, true).await;
                });
            },
            10_000,
        );
    }

    // Without a trigger, the timeouts expire on their own once every philosopher is blocked, as the clock then moves
    // to their deadlines.
    #[test]
    fn dining_philosophers_no_deadlock_without_trigger() {
        shuttle::check_random(
            || {
                shuttle::future::block_on(async move {
                    dining_philosophers(5, false, true).await;
                });
            },
            10_000,
        );
    }

    // Check that without timeouts, the philosophers can deadlock.
    #[test]
    #[should_panic(expected = "deadlock")]
    fn dining_philosophers_with_deadlock() {
        shuttle::check_random(
            || {
                shuttle::future::block_on(async move {
                    dining_philosophers(5, false, false).await;
                });
            },
            10_000,
        );
    }

    // Do an exhaustive check for 2 philosophers.  Since this test takes a while, we mark it ignored.
    #[ignore]
    #[test]
    fn dining_philosophers_no_deadlock_exhaustive() {
        shuttle::check_dfs(
            || {
                shuttle::future::block_on(async move {
                    dining_philosophers(2, true, true).await;
                });
            },
            None,
        );
    }
}

/// Regression test: a trigger applies only in the execution that adds it.
///
/// The first execution adds a trigger that matches every task, and doesn't clear it. The second
/// execution's timeout must not expire.
#[test]
fn trigger_does_not_outlive_its_execution() {
    use shuttle_tokio_impl_inner::time::{timeout, trigger_timeouts};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let executions = Arc::new(AtomicUsize::new(0));
    shuttle::check_random(
        move || {
            if executions.fetch_add(1, Ordering::SeqCst) == 0 {
                trigger_timeouts(|_| true);
            } else {
                let result = shuttle::future::block_on(timeout(Duration::from_secs(1), async {}));
                assert!(
                    result.is_ok(),
                    "the trigger of an earlier execution expired the timeout"
                );
            }
        },
        2,
    );
}

// A task awaits a `sleep` that has elapsed, and then a future that returns `Pending` once without
// registering its waker. Nothing wakes the task after the sleep, so tokio never polls it again, and
// Shuttle must report a deadlock.
#[test]
#[should_panic(expected = "deadlock")]
fn elapsed_sleep_in_poll_does_not_poll_again() {
    shuttle::check_dfs(
        || {
            let waiter = shuttle::future::spawn(async {
                sleep(Duration::ZERO).await;
                let mut polled = false;
                futures::future::poll_fn(|_cx| {
                    if std::mem::replace(&mut polled, true) {
                        std::task::Poll::Ready(())
                    } else {
                        std::task::Poll::Pending
                    }
                })
                .await;
            });
            shuttle::future::block_on(waiter).unwrap();
        },
        None,
    );
}

/// `Timeout` and `Interval` follow Shuttle's time model.
mod time_model {
    use futures::future::{pending, poll_fn, ready};
    use shuttle::scheduler::RandomScheduler;
    use shuttle::sync::Mutex;
    use shuttle::time::constant_stepped::ConstantSteppedTimeModel;
    use shuttle::time::{advance, get_time_model};
    use shuttle::{future, thread, Config, Runner};
    use shuttle_tokio_impl_inner::time::{interval, sleep, timeout, Duration, Instant};
    use std::cell::Cell;
    use std::future::Future;
    use std::pin::pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};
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

    fn run_stepped(iterations: usize, f: impl Fn() + Send + Sync + 'static) {
        let time_model = ConstantSteppedTimeModel::new(std::time::Duration::from_micros(10));
        Runner::new_with_time_model(RandomScheduler::new(iterations), time_model, Config::new()).run(f);
    }

    #[test]
    fn test_stepped_timeout_expired() {
        let time_model = ConstantSteppedTimeModel::new(std::time::Duration::from_micros(10));
        let scheduler = RandomScheduler::new(10);
        let runner = Runner::new_with_time_model(scheduler, time_model, Config::new());
        runner.run(|| {
            future::block_on(async {
                let start = Instant::now();
                let result = timeout(Duration::from_millis(50), async {
                    sleep(Duration::from_millis(100)).await;
                    42
                })
                .await;
                assert!(result.is_err());
                assert_eq!(start.elapsed().as_millis(), 50);
            });
        });
    }

    #[test]
    fn test_stepped_timeout_not_expired() {
        let time_model = ConstantSteppedTimeModel::new(std::time::Duration::from_micros(10));
        let scheduler = RandomScheduler::new(10);
        let runner = Runner::new_with_time_model(scheduler, time_model, Config::new());
        runner.run(|| {
            future::block_on(async {
                let result = timeout(Duration::from_millis(50), async {
                    sleep(Duration::from_millis(20)).await;
                    42
                })
                .await;
                assert_eq!(result.unwrap(), 42);
            });
        });
    }

    // Async timers fire when no task can run, as under the frozen model.
    #[test]
    fn a_timeout_fires_when_nothing_else_can_run() {
        shuttle::check_random(
            || {
                let start = Instant::now();
                let result = future::block_on(timeout(Duration::from_millis(10), std::future::pending::<()>()));
                assert!(result.is_err());
                assert_eq!(start.elapsed(), Duration::from_millis(10));
            },
            1,
        );
    }

    #[test]
    fn zero_timeout_accepts_an_immediately_ready_future() {
        shuttle::check_random(
            || {
                assert_eq!(future::block_on(timeout(Duration::ZERO, ready(42))), Ok(42));
                assert!(future::block_on(timeout(Duration::ZERO, pending::<()>())).is_err());
            },
            1,
        );
    }

    #[test]
    fn timeout_releases_its_registration_when_the_inner_future_completes() {
        shuttle::check_random(
            || {
                let complete = Cell::new(false);
                let counts = Arc::new(CountWake::default());
                let waker = Waker::from(counts.clone());
                let mut cx = Context::from_waker(&waker);
                let inner = poll_fn(|_| if complete.get() { Poll::Ready(42) } else { Poll::Pending });
                let mut timeout = std::pin::pin!(timeout(Duration::from_secs(3600), inner));
                assert!(timeout.as_mut().poll(&mut cx).is_pending());
                complete.set(true);
                assert_eq!(timeout.as_mut().poll(&mut cx), Poll::Ready(Ok(42)));
                // The timer is released; the trigger table keeps the waker until the timeout is dropped.
                assert!(!fire_next_timer());
            },
            1,
        );
    }

    #[test]
    fn dropping_timeout_releases_its_registration() {
        shuttle::check_random(
            || {
                let counts = Arc::new(CountWake::default());
                let waker = Waker::from(counts.clone());
                let mut cx = Context::from_waker(&waker);
                let mut timeout = Box::pin(timeout(Duration::from_secs(3600), pending::<()>()));
                assert!(timeout.as_mut().poll(&mut cx).is_pending());
                drop(timeout);
                assert_eq!(Arc::strong_count(&counts), 2);
                assert!(!fire_next_timer());
            },
            1,
        );
    }

    #[test]
    fn unpark_waker_of_a_timeout_woken_while_no_task_is_runnable() {
        shuttle::check_random(
            || {
                let result = park_block_on(timeout(Duration::from_millis(1), std::future::pending::<()>()));
                assert!(result.is_err());
            },
            10,
        );
    }

    #[test]
    fn timeout_of_duration_max_elapses_when_nothing_else_can_run() {
        run_stepped(10, || {
            let result = future::block_on(timeout(Duration::MAX, std::future::pending::<()>()));
            assert!(result.is_err());
        });
    }

    // A finished timeout leaves nothing behind, so a real deadlock is reported as one.
    #[test]
    #[should_panic(expected = "deadlock")]
    fn deadlock_after_a_finished_timeout_of_duration_max() {
        run_stepped(1, || {
            future::block_on(timeout(Duration::MAX, async {})).unwrap();
            let lock = Mutex::new(());
            let _first = lock.lock().unwrap();
            let _second = lock.lock().unwrap();
        });
    }

    #[test]
    fn test_interval() {
        let time_model = ConstantSteppedTimeModel::new(std::time::Duration::from_micros(10));
        let scheduler = RandomScheduler::new(10);
        let runner = Runner::new_with_time_model(scheduler, time_model, Config::new());
        runner.run(|| {
            future::block_on(async {
                let mut interval = interval(Duration::from_millis(10));
                let start = Instant::now();
                interval.tick().await;
                let first_tick = start.elapsed();
                interval.tick().await;
                let second_tick = start.elapsed();
                interval.tick().await;
                let third_tick = start.elapsed();

                assert_eq!(first_tick.as_millis(), 0);
                assert_eq!(second_tick.as_millis(), 10);
                assert_eq!(third_tick.as_millis(), 20);
            });
        });
    }

    #[test]
    fn poll_tick_advances_to_the_next_period() {
        shuttle::check_random(
            || {
                future::block_on(async {
                    let period = Duration::from_millis(10);
                    let mut interval = interval(period);
                    let first = poll_fn(|cx| interval.poll_tick(cx)).await;
                    let second = poll_fn(|cx| interval.poll_tick(cx)).await;
                    assert_eq!(second - first, period);
                });
            },
            1,
        );
    }

    #[test]
    fn tick_and_poll_tick_share_progress() {
        shuttle::check_random(
            || {
                future::block_on(async {
                    let period = Duration::from_millis(10);
                    let mut interval = interval(period);
                    let first = interval.tick().await;
                    assert_eq!(poll_fn(|cx| interval.poll_tick(cx)).await, first + period);
                    assert_eq!(interval.tick().await, first + period * 2);
                    assert_eq!(poll_fn(|cx| interval.poll_tick(cx)).await, first + period * 3);
                });
            },
            1,
        );
    }

    #[test]
    fn interval_reset_waits_one_period_from_now() {
        shuttle::check_random(
            || {
                future::block_on(async {
                    let period = Duration::from_millis(10);
                    let mut interval = interval(period);
                    interval.tick().await;
                    advance(Duration::from_millis(25));
                    let reset_at = Instant::now();
                    interval.reset();
                    assert_eq!(interval.tick().await, reset_at + period);
                    assert_eq!(interval.tick().await, reset_at + period * 2);
                });
            },
            1,
        );
    }

    #[test]
    fn interval_start_is_set_at_construction() {
        shuttle::check_random(
            || {
                future::block_on(async {
                    let constructed_at = Instant::now();
                    let period = Duration::from_millis(10);
                    let mut interval = interval(period);
                    advance(Duration::from_millis(25));
                    assert_eq!(interval.tick().await, constructed_at);
                    assert_eq!(interval.tick().await, constructed_at + period);
                    assert_eq!(interval.tick().await, constructed_at + period * 2);
                    assert_eq!(interval.tick().await, constructed_at + period * 3);
                });
            },
            1,
        );
    }

    #[test]
    fn dropping_interval_cancels_a_pending_tick() {
        shuttle::check_random(
            || {
                let counts = Arc::new(CountWake::default());
                let waker = Waker::from(counts.clone());
                let mut cx = Context::from_waker(&waker);
                let mut interval = interval(Duration::from_secs(1));
                assert!(interval.poll_tick(&mut cx).is_ready());
                assert!(interval.poll_tick(&mut cx).is_pending());
                drop(interval);
                assert_eq!(Arc::strong_count(&counts), 2);
                assert!(!fire_next_timer());
            },
            1,
        );
    }

    #[test]
    fn disabling_an_interval_stops_its_ticks_and_releases_its_timer() {
        shuttle::check_random(
            || {
                let counts = Arc::new(CountWake::default());
                let waker = Waker::from(counts.clone());
                let mut cx = Context::from_waker(&waker);
                let mut interval = interval(Duration::from_secs(1));
                assert!(interval.poll_tick(&mut cx).is_ready());
                assert!(interval.poll_tick(&mut cx).is_pending());
                interval.disable();
                assert!(!fire_next_timer());
                advance(Duration::from_secs(10));
                assert!(interval.poll_tick(&mut cx).is_pending());
                assert_eq!(counts.0.load(Ordering::SeqCst), 0);
            },
            1,
        );
    }

    #[test]
    fn interval_with_a_period_of_duration_max() {
        shuttle::check_random(
            || {
                future::block_on(async {
                    let mut interval = interval(Duration::MAX);
                    let first = interval.tick().await;
                    let second = interval.tick().await;
                    let third = interval.tick().await;
                    assert!(first < second && second < third);
                });
            },
            1,
        );
    }

    /// `Interval` behaves like tokio's.
    mod interval {
        use super::*;
        use shuttle_tokio_impl_inner::time::MissedTickBehavior;
        use test_log::test;

        /// The instants of the first `n` ticks after a tick due at 10ms is missed until 35ms, relative to the start.
        fn ticks_after_missing_until_35ms(behavior: MissedTickBehavior, n: usize) -> Vec<Duration> {
            future::block_on(async move {
                let start = Instant::now();
                let mut interval = interval(Duration::from_millis(10));
                interval.set_missed_tick_behavior(behavior);
                assert_eq!(interval.missed_tick_behavior(), behavior);
                assert_eq!(interval.tick().await, start);
                thread::sleep(Duration::from_millis(35));
                let mut ticks = Vec::new();
                for _ in 0..n {
                    ticks.push(interval.tick().await - start);
                }
                ticks
            })
        }

        #[test]
        fn missed_ticks() {
            shuttle::check_random(
                || {
                    let ms = Duration::from_millis;
                    assert_eq!(
                        ticks_after_missing_until_35ms(MissedTickBehavior::Burst, 4),
                        [ms(10), ms(20), ms(30), ms(40)]
                    );
                    assert_eq!(
                        ticks_after_missing_until_35ms(MissedTickBehavior::Delay, 3),
                        [ms(10), ms(45), ms(55)]
                    );
                    assert_eq!(
                        ticks_after_missing_until_35ms(MissedTickBehavior::Skip, 3),
                        [ms(10), ms(40), ms(50)]
                    );
                },
                1,
            );
        }

        #[test]
        fn bursts_by_default() {
            shuttle::check_random(
                || {
                    let interval = interval(Duration::from_millis(10));
                    assert_eq!(interval.missed_tick_behavior(), MissedTickBehavior::Burst);
                },
                1,
            );
        }

        #[test]
        #[should_panic(expected = "`period` must be non-zero.")]
        fn zero_period_panics() {
            shuttle::check_random(
                || {
                    let _ = interval(Duration::ZERO);
                },
                1,
            );
        }
    }
}
