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
