use futures::future::poll_fn;
use shuttle::sync::atomic::{AtomicBool, Ordering};
use shuttle::sync::Mutex;
use shuttle::{check_dfs, future, thread};
use std::future::Future;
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
