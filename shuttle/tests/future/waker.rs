use futures::future::poll_fn;
use shuttle::sync::atomic::{AtomicBool, Ordering};
use shuttle::sync::Mutex;
use shuttle::{check_dfs, future, thread};
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use test_log::test;

#[test]
fn wake_after_finish() {
    #[derive(Clone)]
    struct Future1 {
        // We don't care about interleaving this lock; just using it to share the waker across tasks
        waker: std::sync::Arc<std::sync::Mutex<Option<Waker>>>,
    }

    impl Future1 {
        fn new() -> Self {
            Self {
                waker: std::sync::Arc::new(std::sync::Mutex::new(None)),
            }
        }
    }

    impl Future for Future1 {
        type Output = ();

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            *self.waker.lock().unwrap() = Some(cx.waker().clone());
            Poll::Ready(())
        }
    }

    check_dfs(
        || {
            let future1 = Future1::new();

            // Convert `future1` into an `async fn`, which is not allowed to be polled again after
            // returning `Ready`
            let future1_clone = future1.clone();
            future::block_on(async move {
                future1_clone.await;
            });

            let waker = future1.waker.lock().unwrap().take();
            if let Some(waker) = waker {
                waker.wake();
            }
        },
        None,
    )
}

// Test that we can pass wakers across threads and have them work correctly
#[test]
fn wake_during_poll() {
    check_dfs(
        || {
            let waker: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
            let waker_clone = Arc::clone(&waker);
            let signal = Arc::new(AtomicBool::new(false));
            let signal_clone = Arc::clone(&signal);

            // This thread might invoke `wake` before the other task finishes running a single
            // invocation of `poll`. If that happens, that task must not be blocked.
            thread::spawn(move || {
                signal_clone.store(true, Ordering::SeqCst);

                if let Some(waker) = waker_clone.lock().unwrap().take() {
                    waker.wake();
                }
            });

            future::block_on(poll_fn(move |cx| {
                *waker.lock().unwrap() = Some(cx.waker().clone());

                if signal.load(Ordering::SeqCst) {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }));
        },
        None,
    );
}

// Test that a waker invocation doesn't unblock a task that is blocked due to synchronization
// operations
#[test]
fn wake_during_blocked_poll() {
    static RAN_WAKER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    check_dfs(
        || {
            let waker: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
            let waker_clone = Arc::clone(&waker);
            let counter = Arc::new(Mutex::new(0));
            let counter_clone = Arc::clone(&counter);

            thread::spawn(move || {
                let mut counter = counter_clone.lock().unwrap();
                thread::yield_now();
                *counter += 1;
            });

            // If this `wake()` invocation happens while the thread above holds the `counter` lock
            // and the `block_on` task below is blocked waiting to acquire that same lock, then
            // `wake` must not unblock the `block_on` task. That is, `wake` should prevent the task
            // from being blocked *the next time it returns Pending*, not just any time it is
            // blocked.
            thread::spawn(move || {
                if let Some(waker) = waker_clone.lock().unwrap().take() {
                    RAN_WAKER.store(true, Ordering::SeqCst);
                    waker.wake();
                }
            });

            future::block_on(poll_fn(move |cx| {
                *waker.lock().unwrap() = Some(cx.waker().clone());

                let mut counter = counter.lock().unwrap();
                *counter += 1;

                Poll::Ready(())
            }));
        },
        None,
    );
    assert!(RAN_WAKER.load(Ordering::SeqCst), "waker was not invoked by any test");
}

// A future with a lost wakeup: a poll that a wake started checks `ready`, and registers its waker
// again only after the notifier has set `ready` and found no waker to wake. Tokio never polls it
// again, so Shuttle must report a deadlock. The executor must not let the wake that started the
// poll also cause another poll after it.
#[derive(Default)]
struct LostWakeupState {
    ready: bool,
    waker: Option<Waker>,
}

fn lost_wakeup_waiter(state: Arc<Mutex<LostWakeupState>>) -> impl Future<Output = ()> {
    let mut registered = false;
    poll_fn(move |cx| {
        if !registered {
            let mut s = state.lock().unwrap();
            if s.ready {
                return Poll::Ready(());
            }
            s.waker = Some(cx.waker().clone());
            registered = true;
            return Poll::Pending;
        }
        if state.lock().unwrap().ready {
            return Poll::Ready(());
        }
        state.lock().unwrap().waker = Some(cx.waker().clone());
        Poll::Pending
    })
}

fn lost_wakeup_notifier(state: &Mutex<LostWakeupState>) {
    let waker = state.lock().unwrap().waker.take();
    if let Some(waker) = waker {
        waker.wake();
    }
    let waker = {
        let mut s = state.lock().unwrap();
        s.ready = true;
        s.waker.take()
    };
    if let Some(waker) = waker {
        waker.wake();
    }
}

#[test]
#[should_panic(expected = "deadlock")]
fn wake_before_poll_is_consumed_by_spawned_task() {
    check_dfs(
        || {
            let state = Arc::new(Mutex::new(LostWakeupState::default()));
            let waiter = future::spawn(lost_wakeup_waiter(Arc::clone(&state)));
            let notifier = thread::spawn(move || lost_wakeup_notifier(&state));
            notifier.join().unwrap();
            future::block_on(waiter).unwrap();
        },
        None,
    );
}

#[test]
#[should_panic(expected = "deadlock")]
fn wake_before_poll_is_consumed_by_block_on() {
    check_dfs(
        || {
            let state = Arc::new(Mutex::new(LostWakeupState::default()));
            let waiter = lost_wakeup_waiter(Arc::clone(&state));
            let notifier = thread::spawn(move || lost_wakeup_notifier(&state));
            future::block_on(waiter);
            notifier.join().unwrap();
        },
        None,
    );
}

// A future that registers its waker, checks a flag, and then takes two blocking locks. Each
// `lock` runs a `block_on` inside this poll. A wake that arrives during the poll, before or
// between the locks, must still cause another poll after this one returns `Pending`.
struct NestedLocks {
    ready: std::sync::atomic::AtomicBool,
    waker: Mutex<Option<Waker>>,
    lock1: Mutex<()>,
    lock2: Mutex<()>,
}

impl NestedLocks {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ready: std::sync::atomic::AtomicBool::new(false),
            waker: Mutex::new(None),
            lock1: Mutex::new(()),
            lock2: Mutex::new(()),
        })
    }

    fn waiter(self: &Arc<Self>) -> impl Future<Output = ()> {
        let shared = Arc::clone(self);
        poll_fn(move |cx| {
            *shared.waker.lock().unwrap() = Some(cx.waker().clone());
            let ready = shared.ready.load(Ordering::SeqCst);
            drop(shared.lock1.lock().unwrap());
            drop(shared.lock2.lock().unwrap());
            if ready {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
    }

    fn notify(&self) {
        self.ready.store(true, Ordering::SeqCst);
        if let Some(waker) = self.waker.lock().unwrap().take() {
            waker.wake();
        }
    }
}

#[test]
fn wake_during_poll_survives_nested_block_on() {
    check_dfs(
        || {
            let shared = NestedLocks::new();
            let notifier = {
                let shared = Arc::clone(&shared);
                future::spawn(async move { shared.notify() })
            };
            let waiter = future::spawn(shared.waiter());
            future::block_on(async {
                notifier.await.unwrap();
                waiter.await.unwrap();
            });
        },
        None,
    );
}

// The same future, polled by the main thread's `block_on` instead of a future task.
#[test]
fn wake_during_poll_survives_nested_block_on_in_thread_block_on() {
    check_dfs(
        || {
            let shared = NestedLocks::new();
            let notifier = {
                let shared = Arc::clone(&shared);
                future::spawn(async move { shared.notify() })
            };
            future::block_on(shared.waiter());
            future::block_on(notifier).unwrap();
        },
        None,
    );
}

// Lets one task wait until another one signals it, with no scheduling point in the signal.
#[derive(Default)]
struct Signal {
    signalled: std::sync::atomic::AtomicBool,
    waker: std::sync::Mutex<Option<Waker>>,
}

impl Signal {
    fn signal(&self) {
        self.signalled.store(true, Ordering::SeqCst);
        if let Some(waker) = self.waker.lock().unwrap().take() {
            waker.wake();
        }
    }

    fn poll_wait(&self, cx: &mut Context<'_>) -> Poll<()> {
        if self.signalled.load(Ordering::SeqCst) {
            return Poll::Ready(());
        }
        *self.waker.lock().unwrap() = Some(cx.waker().clone());
        Poll::Pending
    }

    fn wait(&self) -> impl Future<Output = ()> + '_ {
        poll_fn(move |cx| self.poll_wait(cx))
    }
}

// A future with a lost wakeup that only a contended blocking lock could hide: its first poll waits
// for a lock that the main thread holds, and returns `Pending` without registering its waker. Tokio
// never polls it again, so Shuttle must report a deadlock. The release that ends the lock's wait
// must not make the task poll the future again.
#[test]
#[should_panic(expected = "deadlock")]
fn release_that_ends_nested_lock_wait_does_not_poll_outer_future() {
    check_dfs(
        || {
            let lock = Arc::new(Mutex::new(()));
            let waiting = Arc::new(Signal::default());
            let guard = lock.lock().unwrap();
            let waiter = {
                let lock = Arc::clone(&lock);
                let waiting = Arc::clone(&waiting);
                let mut polled = false;
                future::spawn(poll_fn(move |_cx| {
                    if polled {
                        return Poll::Ready(());
                    }
                    polled = true;
                    // The lock waits, because nothing can run between the signal and the lock.
                    waiting.signal();
                    drop(lock.lock().unwrap());
                    Poll::Pending
                }))
            };
            future::block_on(waiting.wait());
            drop(guard);
            future::block_on(waiter).unwrap();
        },
        None,
    );
}

// A future whose poll registers its waker and then runs a `block_on` on an inner future, which
// waits for `ready`. Another task wakes the outer future, and then sets `ready` and wakes the inner
// one. The wake of the outer future must not end the inner `block_on`'s wait: in tokio, the thread
// waits there until the inner waker is woken.
#[test]
fn outer_wake_does_not_end_nested_block_on() {
    #[derive(Default)]
    struct Shared {
        outer: std::sync::Mutex<Option<Waker>>,
        inner: std::sync::Mutex<Option<Waker>>,
        ready: std::sync::atomic::AtomicBool,
        inner_polls: std::sync::atomic::AtomicUsize,
        inner_wakes: std::sync::atomic::AtomicUsize,
    }

    check_dfs(
        || {
            let shared = Arc::new(Shared::default());
            let waiter = {
                let shared = Arc::clone(&shared);
                future::spawn(poll_fn(move |cx| {
                    *shared.outer.lock().unwrap() = Some(cx.waker().clone());
                    future::block_on(poll_fn(|cx| {
                        shared.inner_polls.fetch_add(1, Ordering::SeqCst);
                        *shared.inner.lock().unwrap() = Some(cx.waker().clone());
                        if shared.ready.load(Ordering::SeqCst) {
                            Poll::Ready(())
                        } else {
                            Poll::Pending
                        }
                    }));
                    Poll::Ready(())
                }))
            };
            let notifier = {
                let shared = Arc::clone(&shared);
                future::spawn(async move {
                    let outer = shared.outer.lock().unwrap().take();
                    if let Some(waker) = outer {
                        waker.wake();
                    }
                    future::yield_now().await;
                    shared.ready.store(true, Ordering::SeqCst);
                    let inner = shared.inner.lock().unwrap().take();
                    if let Some(waker) = inner {
                        shared.inner_wakes.fetch_add(1, Ordering::SeqCst);
                        waker.wake();
                    }
                })
            };
            future::block_on(async {
                waiter.await.unwrap();
                notifier.await.unwrap();
            });
            let polls = shared.inner_polls.load(Ordering::SeqCst);
            let wakes = shared.inner_wakes.load(Ordering::SeqCst);
            assert!(
                polls <= wakes + 1,
                "the inner future had {polls} polls after {wakes} wakes"
            );
        },
        None,
    );
}

// Three levels: a future task's poll runs a `block_on`, whose future's poll runs another `block_on`.
// While the task waits in the innermost one, another task wakes the outer future and the middle one,
// and then the inner one. Only the inner wake may end the innermost wait, and each of the other two
// wakes must give its own future one more poll.
#[test]
fn three_levels_each_wake_reaches_its_own_block_on() {
    #[derive(Default)]
    struct Shared {
        outer: std::sync::Mutex<Option<Waker>>,
        middle: std::sync::Mutex<Option<Waker>>,
        inner: std::sync::Mutex<Option<Waker>>,
        inner_ready: std::sync::atomic::AtomicBool,
        inner_waiting: Signal,
        outer_polls: std::sync::atomic::AtomicUsize,
        middle_polls: std::sync::atomic::AtomicUsize,
        inner_polls: std::sync::atomic::AtomicUsize,
        inner_wakes: std::sync::atomic::AtomicUsize,
    }

    check_dfs(
        || {
            let shared = Arc::new(Shared::default());
            let waiter = {
                let shared = Arc::clone(&shared);
                future::spawn(poll_fn(move |cx| {
                    *shared.outer.lock().unwrap() = Some(cx.waker().clone());
                    if shared.outer_polls.fetch_add(1, Ordering::SeqCst) > 0 {
                        return Poll::Ready(());
                    }
                    future::block_on(poll_fn(|cx| {
                        *shared.middle.lock().unwrap() = Some(cx.waker().clone());
                        if shared.middle_polls.fetch_add(1, Ordering::SeqCst) > 0 {
                            return Poll::Ready(());
                        }
                        future::block_on(poll_fn(|cx| {
                            shared.inner_polls.fetch_add(1, Ordering::SeqCst);
                            *shared.inner.lock().unwrap() = Some(cx.waker().clone());
                            if shared.inner_ready.load(Ordering::SeqCst) {
                                return Poll::Ready(());
                            }
                            shared.inner_waiting.signal();
                            Poll::Pending
                        }));
                        Poll::Pending
                    }));
                    Poll::Pending
                }))
            };
            let notifier = {
                let shared = Arc::clone(&shared);
                future::spawn(async move {
                    shared.inner_waiting.wait().await;
                    for waker in [&shared.outer, &shared.middle] {
                        let waker = waker.lock().unwrap().take();
                        waker.expect("registered before the inner future waits").wake();
                    }
                    future::yield_now().await;
                    shared.inner_ready.store(true, Ordering::SeqCst);
                    let inner = shared.inner.lock().unwrap().take();
                    if let Some(waker) = inner {
                        shared.inner_wakes.fetch_add(1, Ordering::SeqCst);
                        waker.wake();
                    }
                })
            };
            future::block_on(async {
                waiter.await.unwrap();
                notifier.await.unwrap();
            });
            let polls = shared.inner_polls.load(Ordering::SeqCst);
            let wakes = shared.inner_wakes.load(Ordering::SeqCst);
            assert!(
                polls <= wakes + 1,
                "the inner future had {polls} polls after {wakes} wakes"
            );
            assert_eq!(shared.middle_polls.load(Ordering::SeqCst), 2);
            assert_eq!(shared.outer_polls.load(Ordering::SeqCst), 2);
        },
        None,
    );
}

// A poll catches a panic out of a `block_on` inside it, after a lock in that `block_on` waited. The
// task's waker must still wake the task after the poll returns `Pending`.
#[test]
fn caught_panic_in_nested_block_on_leaves_task_wakeable() {
    check_dfs(
        || {
            let lock = Arc::new(Mutex::new(()));
            let signal = Arc::new(Signal::default());
            let guard = lock.lock().unwrap();
            let waiter = {
                let lock = Arc::clone(&lock);
                let signal = Arc::clone(&signal);
                let mut caught = false;
                future::spawn(poll_fn(move |cx| {
                    if !caught {
                        caught = true;
                        let result = catch_unwind(AssertUnwindSafe(|| {
                            future::block_on(async {
                                let _guard = lock.lock();
                                if caught {
                                    panic!("panic in a nested block_on");
                                }
                            })
                        }));
                        assert!(result.is_err());
                    }
                    signal.poll_wait(cx)
                }))
            };
            thread::yield_now();
            drop(guard);
            thread::yield_now();
            signal.signal();
            future::block_on(waiter).unwrap();
        },
        None,
    );
}

// Runs a future task whose first poll calls `call`, and then returns `Pending` without registering
// its waker. Tokio never polls such a task again, so Shuttle must report a deadlock.
fn pending_after_first_poll_that_calls(call: fn()) {
    check_dfs(
        move || {
            let mut polled = false;
            let waiter = future::spawn(poll_fn(move |_cx| {
                if polled {
                    return Poll::Ready(());
                }
                polled = true;
                call();
                Poll::Pending
            }));
            future::block_on(waiter).unwrap();
        },
        None,
    );
}

// In tokio, `std::thread::yield_now` doesn't wake the task that calls it.
#[test]
#[should_panic(expected = "deadlock")]
fn yield_now_in_poll_does_not_poll_again() {
    pending_after_first_poll_that_calls(thread::yield_now);
}

// Nor does `std::hint::spin_loop`, which a spin lock in a poll calls.
#[test]
#[should_panic(expected = "deadlock")]
fn spin_loop_in_poll_does_not_poll_again() {
    pending_after_first_poll_that_calls(shuttle::hint::spin_loop);
}
