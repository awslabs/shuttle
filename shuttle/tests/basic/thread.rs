use shuttle::current::{get_name_for_task, me};
use shuttle::sync::{Barrier, Condvar, Mutex};
use shuttle::{check_dfs, check_random, future, thread};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use test_log::test;

#[test]
fn thread_yield_point() {
    let success = Arc::new(AtomicU8::new(0));
    let success_clone = Arc::clone(&success);

    // We want to see executions that include both threads running first.
    // Spawn no longer itself produces a switch, but accessing any Shuttle primitive will allow
    // either thread to run its visible operations first.
    check_random(
        move || {
            let flag = Arc::new(shuttle::sync::atomic::AtomicBool::new(false));
            let flag_clone = Arc::clone(&flag);

            thread::spawn(move || {
                flag_clone.store(true, Ordering::SeqCst);
            });

            if flag.load(Ordering::SeqCst) {
                success.fetch_or(0x1, Ordering::SeqCst);
            } else {
                success.fetch_or(0x2, Ordering::SeqCst);
            }
        },
        100,
    );

    assert_eq!(success_clone.load(Ordering::SeqCst), 0x3);
}

#[test]
fn thread_scope() {
    check_dfs(
        || {
            let mut trigger = false;
            thread::scope(|s| {
                s.spawn(|| {
                    trigger = true;
                });
            });
            assert!(trigger);
        },
        None,
    );
}

#[test]
fn thread_scope_multiple() {
    check_dfs(
        || {
            let mut data = vec![1, 2, 3, 4, 5, 6];

            thread::scope(|s| {
                let (left, right) = data.split_at_mut(3);

                s.spawn(|| {
                    for x in left {
                        *x *= 10;
                    }
                });

                s.spawn(|| {
                    for x in right {
                        *x += 100;
                    }
                });
            });

            assert_eq!(data, vec![10, 20, 30, 104, 105, 106]);
        },
        None,
    );
}

#[test]
fn thread_scope_join() {
    check_dfs(
        || {
            let num = Mutex::new(10);

            thread::scope(|s| {
                let handle = s.spawn(|| {
                    let mut num_guard = num.lock().unwrap();
                    *num_guard *= 10;
                    *num_guard
                });

                assert_eq!(handle.join().unwrap(), 100);

                let handle = s.spawn(|| {
                    let mut num_guard = num.lock().unwrap();
                    *num_guard += 10;
                    *num_guard
                });

                assert_eq!(handle.join().unwrap(), 110);
            });

            assert_eq!(*num.lock().unwrap(), 110);
        },
        None,
    );
}

/// Sets its flag when it is dropped, after a scheduling point, so that a scope that ends while the
/// value is being dropped finds the flag unset.
struct SetOnDrop<'a>(&'a AtomicBool);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        thread::yield_now();
        self.0.store(true, Ordering::SeqCst);
    }
}

// The result of a scoped thread whose handle is gone is dropped before the scope ends, as in std,
// because the result can borrow from the scope's environment (#448).
#[test]
fn thread_scope_waits_for_unjoined_result() {
    check_dfs(
        || {
            let dropped = AtomicBool::new(false);
            thread::scope(|s| {
                s.spawn(|| SetOnDrop(&dropped));
            });
            assert!(dropped.load(Ordering::SeqCst));
        },
        None,
    );
}

// The same holds when the handle is dropped while the thread drops its thread-local values.
#[test]
fn thread_scope_waits_for_result_of_handle_dropped_late() {
    struct YieldOnDrop;

    impl Drop for YieldOnDrop {
        fn drop(&mut self) {
            thread::yield_now();
        }
    }

    shuttle::thread_local! {
        static LOCAL: YieldOnDrop = const { YieldOnDrop };
    }

    check_dfs(
        || {
            let dropped = AtomicBool::new(false);
            thread::scope(|s| {
                let handle = s.spawn(|| {
                    LOCAL.with(|_| ());
                    SetOnDrop(&dropped)
                });
                thread::yield_now();
                drop(handle);
            });
            assert!(dropped.load(Ordering::SeqCst));
        },
        None,
    );
}

// The last scoped thread to finish wakes the scope's owner only when the owner waits for the scope
// to end. Here the owner waits in `join` for another thread instead, and gets that thread's result
// (#449).
#[test]
fn thread_scope_end_does_not_wake_a_join() {
    check_dfs(
        || {
            thread::scope(|s| {
                s.spawn(|| {});
                let handle = thread::spawn(|| {
                    thread::yield_now();
                    42
                });
                assert_eq!(handle.join().unwrap(), 42);
            });
        },
        None,
    );
}

// Nor does an outer scope's last thread end an inner scope of the same owner while the inner
// scope's thread still uses what it borrowed.
#[test]
fn thread_scope_end_does_not_end_an_inner_scope() {
    check_dfs(
        || {
            let mut done = false;
            thread::scope(|outer| {
                outer.spawn(|| {});
                thread::scope(|inner| {
                    inner.spawn(|| {
                        thread::yield_now();
                        done = true;
                    });
                });
                assert!(done);
            });
        },
        None,
    );
}

// A scope waits for its threads even when its function panics, as in std, because the panic drops
// what the threads borrow as it unwinds. Here a destructor takes a scheduling point after the value
// that the thread borrows is dropped, so a scope that didn't wait could let the thread see it dropped.
#[test]
fn thread_scope_waits_for_threads_when_its_function_panics() {
    struct MarkDropped(AtomicBool);

    impl Drop for MarkDropped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    struct YieldOnDrop;

    impl Drop for YieldOnDrop {
        fn drop(&mut self) {
            thread::yield_now();
        }
    }

    check_dfs(
        || {
            let used_after_drop = AtomicBool::new(false);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _yield = YieldOnDrop;
                let borrowed = MarkDropped(AtomicBool::new(false));
                thread::scope(|s| {
                    s.spawn(|| {
                        thread::yield_now();
                        if borrowed.0.load(Ordering::SeqCst) {
                            used_after_drop.store(true, Ordering::SeqCst);
                        }
                    });
                    panic!("the scope's function panicked");
                });
            }));
            assert!(result.is_err());
            assert!(!used_after_drop.load(Ordering::SeqCst));
        },
        None,
    );
}

#[test]
fn thread_join() {
    check_random(
        || {
            let lock = Arc::new(Mutex::new(false));
            let lock_clone = Arc::clone(&lock);
            let handle = thread::spawn(move || {
                *lock_clone.lock().unwrap() = true;
                1
            });
            let ret = handle.join();
            assert_eq!(ret.unwrap(), 1);
            assert!(*lock.lock().unwrap());
        },
        100,
    );
}

#[test]
fn thread_join_drop() {
    check_random(
        || {
            let lock = Arc::new(Mutex::new(false));
            let lock_clone = Arc::clone(&lock);
            let handle = thread::spawn(move || {
                *lock_clone.lock().unwrap() = true;
                1
            });
            drop(handle);
            *lock.lock().unwrap() = true;
        },
        100,
    );
}

#[test]
fn thread_builder_name() {
    check_random(
        || {
            let builder = thread::Builder::new().name("producer".into());
            let handle = builder
                .spawn(|| {
                    let name = String::from(get_name_for_task(me()).unwrap());
                    assert_eq!(name, "producer");
                    thread::yield_now();
                })
                .unwrap();
            assert_eq!(handle.thread().name().unwrap(), "producer");
        },
        100,
    );
}

/// The address of a stack local of the running thread, which identifies the stack it runs on.
fn stack_address() -> usize {
    let local = 0u8;
    std::hint::black_box(&local) as *const u8 as usize
}

/// A finished thread's stack goes back to the pool as soon as the thread finishes, so threads
/// spawned later in the same execution run on it again instead of each getting a stack of its own.
/// Without that, the memory an execution uses grows with the number of threads it has ever spawned.
#[test]
fn finished_thread_stack_is_reused() {
    check_random(
        || {
            let stacks = Arc::new(Mutex::new(HashSet::new()));
            // Spawned and joined one after the other, so only ever one of them is alive, and each
            // finds the previous one's stack waiting in the pool.
            for _ in 0..20 {
                let stacks = Arc::clone(&stacks);
                thread::spawn(move || {
                    stacks.lock().unwrap().insert(stack_address());
                })
                .join()
                .unwrap();
            }
            assert_eq!(
                stacks.lock().unwrap().len(),
                1,
                "every thread should have run on the same reused stack"
            );
        },
        10,
    );
}

/// Use at least `depth` KiB of stack, in frames smaller than a page, so that running out of stack
/// faults on the guard page instead of writing past it. A frame is about 1 KiB at `-O` and about
/// 2 KiB unoptimized, so pick a `depth` that clears the stack under test in both profiles.
fn use_stack(depth: usize) -> u8 {
    let frame = std::hint::black_box([depth as u8; 1024]);
    if depth == 0 {
        frame[0]
    } else {
        frame[1023].wrapping_add(use_stack(depth - 1))
    }
}

/// The default stack is as large as a std thread's (2 MiB), so code that fits on a std thread also
/// fits on a Shuttle thread and the main task.
#[test]
fn default_stack_is_as_large_as_std() {
    check_dfs(
        || {
            // 640 frames is ~660 KiB at `-O` and ~1.3 MiB unoptimized: under 2 MiB in both
            // profiles, and far over the 60 KiB default Shuttle had before.
            use_stack(640);
            thread::spawn(|| use_stack(640)).join().unwrap();
        },
        None,
    );
}

/// A thread built with a larger stack than another thread's gets one, even when the smaller stack of a
/// thread that already finished in the same execution is waiting in the pool.
///
/// A regression here overflows the builder thread's stack, which faults on the coroutine's guard
/// page rather than panicking, so it takes the whole test binary with it. The non-destructive
/// version of this check is `recycled_continuation_has_a_large_enough_stack` in the engine; these
/// two tests are what catch the same mistake end to end.
#[test]
fn thread_builder_stack_size() {
    check_dfs(
        || {
            thread::Builder::new()
                .stack_size(1 << 16)
                .spawn(|| {})
                .unwrap()
                .join()
                .unwrap();

            // 128 frames is ~132 KiB at `-O` and ~269 KiB unoptimized: over the 64 KiB stack of
            // the first thread in both profiles, and well under the 1 MiB this thread asks for.
            thread::Builder::new()
                .stack_size(1 << 20)
                .spawn(|| use_stack(128))
                .unwrap()
                .join()
                .unwrap();
        },
        None,
    );
}

/// The pool outlives each execution, so a stack freed by a thread in one execution must not be
/// handed to a larger-stacked thread in the next. Two parents each spawn a child with a different
/// stack size, so the scheduler varies which child is created first, and therefore which pooled
/// stack each one is offered.
#[test]
fn thread_builder_stack_size_across_executions() {
    check_dfs(
        || {
            let small = thread::spawn(|| {
                thread::Builder::new()
                    .stack_size(1 << 16)
                    .spawn(|| use_stack(8))
                    .unwrap()
                    .join()
                    .unwrap()
            });
            let large = thread::spawn(|| {
                thread::Builder::new()
                    .stack_size(1 << 20)
                    .spawn(|| use_stack(128))
                    .unwrap()
                    .join()
                    .unwrap()
            });
            small.join().unwrap();
            large.join().unwrap();
        },
        None,
    );
}

#[test]
fn thread_identity() {
    check_dfs(
        || {
            let lock = std::sync::Arc::new(Mutex::new(None));
            let lock2 = lock.clone();

            let builder = thread::Builder::new().name("producer".into());
            let _handle = builder
                .spawn(move || {
                    let me = thread::current();
                    assert_eq!(me.name(), Some("producer"));
                    let id = me.id();

                    thread::yield_now();

                    let me = thread::current();
                    assert_eq!(me.name(), Some("producer"));
                    assert_eq!(me.id(), id);

                    *lock2.lock().unwrap() = Some(id);
                })
                .unwrap();

            let id = *lock.lock().unwrap();
            if let Some(id) = id {
                assert_ne!(id, thread::current().id());
            }
        },
        None,
    );
}

/// Thread local tests
///
/// The first three are based on Loom's thread local tests:
/// https://github.com/tokio-rs/loom/blob/562211da5978f729e5728667566636c34c9cbc8b/tests/thread_local.rs
mod thread_local {
    use super::*;
    use shuttle::thread::LocalKey;
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use test_log::test;

    #[test]
    fn basic() {
        shuttle::thread_local! {
            static THREAD_LOCAL: RefCell<usize> = RefCell::new(1);
        }

        fn do_test(n: usize) {
            THREAD_LOCAL.with(|local| {
                assert_eq!(*local.borrow(), 1);
            });
            THREAD_LOCAL.with(|local| {
                assert_eq!(*local.borrow(), 1);
                *local.borrow_mut() = n;
                assert_eq!(*local.borrow(), n);
            });
            THREAD_LOCAL.with(|local| {
                assert_eq!(*local.borrow(), n);
            });
        }

        check_dfs(
            || {
                let t1 = thread::spawn(|| do_test(2));

                let t2 = thread::spawn(|| do_test(3));

                do_test(4);

                t1.join().unwrap();
                t2.join().unwrap();
            },
            None,
        );
    }

    #[test]
    fn nested_with() {
        shuttle::thread_local! {
            static LOCAL1: RefCell<usize> = RefCell::new(1);
            static LOCAL2: RefCell<usize> = RefCell::new(2);
        }

        check_dfs(
            || {
                LOCAL1.with(|local1| *local1.borrow_mut() = LOCAL2.with(|local2| *local2.borrow()));
                LOCAL1.with(|local1| assert_eq!(*local1.borrow(), 2));
            },
            None,
        );
    }

    struct CountDrops {
        drops: &'static AtomicUsize,
        dummy: bool,
    }

    impl Drop for CountDrops {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::Release);
        }
    }

    impl CountDrops {
        fn new(drops: &'static AtomicUsize) -> Self {
            Self { drops, dummy: true }
        }
    }

    #[test]
    fn drop() {
        static DROPS: AtomicUsize = AtomicUsize::new(0);

        shuttle::thread_local! {
            static DROPPED_LOCAL: CountDrops = CountDrops::new(&DROPS);
        }

        check_dfs(
            || {
                // Reset the drop counter. We don't count drops with a fresh AtomicUsize within the test
                // because we want to be able to check the drop counter *after* the last thread exits.
                // If this is the first iteration, drops will be 0, otherwise it should be 3 (set by the
                // previous iteration of the test).
                let drops = DROPS.swap(0, Ordering::SeqCst);
                assert!(drops == 0 || drops == 3);

                let thd = thread::spawn(|| {
                    // force access to the thread local so that it's initialized.
                    DROPPED_LOCAL.with(|local| assert!(local.dummy));
                    assert_eq!(DROPS.load(Ordering::SeqCst), 0);
                });
                thd.join().unwrap();

                // When the first spawned thread completed, its copy of the thread local should have
                // been dropped.
                assert_eq!(DROPS.load(Ordering::SeqCst), 1);

                let thd = thread::spawn(|| {
                    // force access to the thread local so that it's initialized.
                    DROPPED_LOCAL.with(|local| assert!(local.dummy));
                    assert_eq!(DROPS.load(Ordering::SeqCst), 1);
                });
                thd.join().unwrap();

                // When the second spawned thread completed, its copy of the thread local should have
                // been dropped as well.
                assert_eq!(DROPS.load(Ordering::SeqCst), 2);

                // force access to the thread local so that it's initialized.
                DROPPED_LOCAL.with(|local| assert!(local.dummy));
            },
            None,
        );

        // Finally, when the test's "main thread" completes, its copy of the local should also be
        // dropped. Because we reset the `DROPS` static to 0 at the start of each iteration, we know
        // the correct value here regardless of how many iterations run.
        assert_eq!(DROPS.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn drop_main_thread() {
        static DROPS: AtomicUsize = AtomicUsize::new(0);
        shuttle::thread_local! {
            static DROPPED_LOCAL: CountDrops = CountDrops::new(&DROPS);
        }
        let seen_drop_counters = Arc::new(std::sync::Mutex::new(HashSet::new()));
        let seen_drop_counters_clone = seen_drop_counters.clone();

        check_dfs(
            move || {
                DROPS.store(0, Ordering::SeqCst);
                let seen_drop_counters = seen_drop_counters.clone();
                let _thd = thread::spawn(move || {
                    // force access to the thread local so that it's initialized
                    DROPPED_LOCAL.with(|local| assert!(local.dummy));
                    // record the current drop counter
                    seen_drop_counters.lock().unwrap().insert(DROPS.load(Ordering::SeqCst));
                });

                thread::yield_now(); // thread-local operations are not visible, so we must manually allow a switch
                                     // force access to the thread local so that it's initialized
                DROPPED_LOCAL.with(|local| assert!(local.dummy));
            },
            None,
        );

        // We should have seen both orderings. In particular, it should be possible for the main
        // thread to drop its thread local before the spawned thread.
        assert_eq!(
            Arc::try_unwrap(seen_drop_counters_clone).unwrap().into_inner().unwrap(),
            HashSet::from([0, 1])
        );
    }

    // Like `drop`, but the destructor for one thread local initializes another thread local, and so
    // both destructors must be run (which Loom doesn't do)
    #[test]
    fn drop_init() {
        struct TouchOnDrop(CountDrops, &'static LocalKey<CountDrops>);

        impl Drop for TouchOnDrop {
            fn drop(&mut self) {
                self.1.with(|local| assert!(local.dummy));
            }
        }

        static DROPS: AtomicUsize = AtomicUsize::new(0);

        shuttle::thread_local! {
            static LOCAL1: CountDrops = CountDrops::new(&DROPS);
            static LOCAL2: TouchOnDrop = TouchOnDrop(CountDrops::new(&DROPS), &LOCAL1);
        }

        check_dfs(
            || {
                let drops = DROPS.swap(0, Ordering::SeqCst);
                // Same story as the `drop` test above, but the main thread only initializes LOCAL1
                // and not LOCAL2, so its destructors only trigger one drop.
                assert!(drops == 0 || drops == 3);

                let thd = thread::spawn(|| {
                    // force access to LOCAL2 so that it's initialized.
                    LOCAL2.with(|local| assert!(local.0.dummy));
                    assert_eq!(DROPS.load(Ordering::SeqCst), 0);
                });
                thd.join().unwrap();

                // When the first spawned thread completed, its copy of LOCAL2 should drop, and
                // LOCAL2's dtor initializes LOCAL1, which then also needs to be dropped. So we
                // should have run two CountDrops dtors by this point.
                assert_eq!(DROPS.load(Ordering::SeqCst), 2);

                // force access to LOCAL1 so that it's initialized.
                LOCAL1.with(|local| assert!(local.dummy));
            },
            None,
        );

        // The main thread only initializes LOCAL1 and not LOCAL2, so it only triggers one more drop
        assert_eq!(DROPS.load(Ordering::SeqCst), 3);
    }

    // Runs some synchronization code in the Drop handler
    #[test]
    fn drop_lock() {
        // Slightly funky type: the RefCell gives interior mutability, the Option allows us to
        // initialize the static before the lock is constructed.
        struct LockOnDrop(RefCell<Option<Arc<Mutex<usize>>>>);

        impl Drop for LockOnDrop {
            fn drop(&mut self) {
                *self.0.borrow_mut().as_ref().unwrap().lock().unwrap() += 1;
            }
        }

        shuttle::thread_local! {
            static LOCAL: LockOnDrop = LockOnDrop(RefCell::new(None));
        }

        check_dfs(
            || {
                let lock = Arc::new(Mutex::new(0));

                let thd = {
                    let lock = Arc::clone(&lock);
                    thread::spawn(move || {
                        // initialize LOCAL with the lock
                        LOCAL.with(|local| *local.0.borrow_mut() = Some(lock.clone()));
                        assert_eq!(*lock.lock().unwrap(), 0);
                    })
                };
                thd.join().unwrap();

                // When the first spawned thread completed, its copy of LOCAL should drop, and bump
                // the lock counter by 1.
                assert_eq!(*lock.lock().unwrap(), 1);
            },
            None,
        );
    }

    /// A thread's slot for a `DestroyedLastKey` is destroyed after its other thread-locals, even
    /// when it was created first, so their destructors can still use it. A `LocalKey`'s slot is
    /// destroyed in creation order, so it is already gone for them.
    #[test]
    fn destroyed_last_key() {
        use std::cell::Cell;
        use std::marker::PhantomData;

        static DESTROYED_LAST: shuttle_engine::thread_support::DestroyedLastKey<Cell<u32>> =
            shuttle_engine::thread_support::DestroyedLastKey::new(|| Cell::new(1));
        static DESTROYED_IN_ORDER: LocalKey<Cell<u32>> = LocalKey {
            init: || Cell::new(2),
            _p: PhantomData,
        };
        static SEEN: std::sync::Mutex<Vec<(Option<u32>, Option<u32>)>> = std::sync::Mutex::new(Vec::new());

        struct ReadsKeysOnDrop;

        impl Drop for ReadsKeysOnDrop {
            fn drop(&mut self) {
                SEEN.lock().unwrap().push((
                    DESTROYED_LAST.try_with(Cell::get).ok(),
                    DESTROYED_IN_ORDER.try_with(Cell::get).ok(),
                ));
            }
        }

        shuttle::thread_local! {
            static READS_KEYS_ON_DROP: RefCell<Option<ReadsKeysOnDrop>> = const { RefCell::new(None) };
        }

        check_dfs(
            || {
                SEEN.lock().unwrap().clear();
                thread::spawn(|| {
                    // Both slots are created before the thread-local that reads them when it drops.
                    DESTROYED_LAST.try_with(|_| ()).unwrap();
                    DESTROYED_IN_ORDER.with(|_| ());
                    READS_KEYS_ON_DROP.with(|reads| *reads.borrow_mut() = Some(ReadsKeysOnDrop));
                })
                .join()
                .unwrap();
                assert_eq!(*SEEN.lock().unwrap(), [(Some(1), None)]);
            },
            None,
        );
    }

    /// Creating a thread's slot for a key takes two accesses to the execution state, one to find
    /// that there is no slot and one to create it. A `tracing` subscriber that uses the key on the
    /// event for the second creates the slot first, and the access that started it uses that slot.
    #[test]
    fn slot_created_by_a_subscriber_while_it_is_created() {
        use std::cell::Cell;
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::Layer;

        shuttle::thread_local! {
            static KEY: Cell<u32> = Cell::new(7);
        }
        static ARMED: AtomicBool = AtomicBool::new(false);
        static EVENTS: AtomicUsize = AtomicUsize::new(0);

        struct UsesKeyOnSecondEvent;

        impl<S: tracing::Subscriber> Layer<S> for UsesKeyOnSecondEvent {
            fn on_event(&self, _: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
                if ARMED.load(Ordering::SeqCst) && EVENTS.fetch_add(1, Ordering::SeqCst) == 1 {
                    assert_eq!(KEY.with(Cell::get), 7);
                }
            }
        }

        let subscriber = tracing_subscriber::registry()
            .with(UsesKeyOnSecondEvent.with_filter(tracing_subscriber::filter::LevelFilter::TRACE));
        tracing::subscriber::with_default(subscriber, || {
            check_dfs(
                || {
                    thread::spawn(|| {
                        EVENTS.store(0, Ordering::SeqCst);
                        ARMED.store(true, Ordering::SeqCst);
                        let value = KEY.with(Cell::get);
                        ARMED.store(false, Ordering::SeqCst);
                        assert_eq!(value, 7);
                        assert!(EVENTS.load(Ordering::SeqCst) >= 2, "the subscriber never used the key");
                    })
                    .join()
                    .unwrap();
                },
                None,
            );
        });
    }

    /// The result of a task that nobody can join any more, a detached future task's output or the
    /// return value of a thread whose `JoinHandle` is gone, is dropped before the task's
    /// thread-locals, as std drops a thread's, so its destructor can still use them.
    #[test]
    fn unjoinable_result_is_dropped_before_thread_locals() {
        use shuttle::sync::mpsc;
        use std::cell::Cell;

        shuttle::thread_local! {
            static LOCAL: Cell<u32> = const { Cell::new(0) };
        }

        struct SendsLocalOnDrop(mpsc::Sender<u32>);

        impl Drop for SendsLocalOnDrop {
            fn drop(&mut self) {
                self.0.send(LOCAL.with(Cell::get)).unwrap();
            }
        }

        check_dfs(
            || {
                let (seen_tx, seen_rx) = mpsc::channel();
                let (dropped_tx, dropped_rx) = mpsc::channel::<()>();
                let (thread_seen_tx, thread_dropped_rx) = (seen_tx.clone(), dropped_rx);
                std::mem::drop(thread::spawn(move || {
                    LOCAL.with(|local| local.set(1));
                    // Only once the `JoinHandle` is gone
                    thread_dropped_rx.recv().unwrap();
                    SendsLocalOnDrop(thread_seen_tx)
                }));
                dropped_tx.send(()).unwrap();
                assert_eq!(seen_rx.recv().unwrap(), 1);

                let (dropped_tx, dropped_rx) = mpsc::channel::<()>();
                std::mem::drop(future::spawn(async move {
                    LOCAL.with(|local| local.set(2));
                    dropped_rx.recv().unwrap();
                    SendsLocalOnDrop(seen_tx)
                }));
                dropped_tx.send(()).unwrap();
                assert_eq!(seen_rx.recv().unwrap(), 2);
            },
            None,
        );
    }

    /// The `Cell` and `RefCell` methods std's `LocalKey` has, on the value of the running task.
    /// `set` does not run the initializer, which here would panic.
    #[test]
    fn cell_and_refcell_methods() {
        use std::cell::Cell;

        shuttle::thread_local! {
            static COUNT: Cell<usize> = panic!("the Cell initializer ran");
            static NAMES: RefCell<Vec<&'static str>> = panic!("the RefCell initializer ran");
        }

        check_dfs(
            || {
                COUNT.set(1);
                assert_eq!(COUNT.get(), 1);
                assert_eq!(COUNT.replace(2), 1);
                assert_eq!(COUNT.take(), 2);
                assert_eq!(COUNT.get(), 0, "`take` left `Default::default()`");

                NAMES.set(vec!["parent"]);
                NAMES.with_borrow(|names| assert_eq!(names.as_slice(), ["parent"]));
                NAMES.with_borrow_mut(|names| names.push("also the parent"));
                assert_eq!(NAMES.replace(vec!["replaced"]).len(), 2);
                assert_eq!(NAMES.take(), ["replaced"]);
                NAMES.with_borrow(|names| assert!(names.is_empty(), "`take` left `Vec::default()`"));

                // The spawned task has its own value of each key, which `set` creates there too.
                thread::spawn(|| {
                    COUNT.set(7);
                    assert_eq!(COUNT.get(), 7);
                    NAMES.set(vec!["child"]);
                    NAMES.with_borrow(|names| assert_eq!(names.as_slice(), ["child"]));
                })
                .join()
                .unwrap();

                assert_eq!(COUNT.get(), 0);
                NAMES.with_borrow(|names| assert!(names.is_empty()));
            },
            None,
        );
    }

    /// A `LocalKey` has the same auto traits as `std::thread::LocalKey`, whatever it holds.
    #[test]
    fn auto_traits() {
        use std::cell::Cell;
        use std::panic::{RefUnwindSafe, UnwindSafe};

        fn send_sync_unwind_safe<T: Send + Sync + UnwindSafe + RefUnwindSafe>() {}

        send_sync_unwind_safe::<LocalKey<RefCell<usize>>>();
        send_sync_unwind_safe::<std::thread::LocalKey<RefCell<usize>>>();
        send_sync_unwind_safe::<LocalKey<Rc<Cell<usize>>>>();
        send_sync_unwind_safe::<std::thread::LocalKey<Rc<Cell<usize>>>>();
    }

    // Like `nested_with` but just testing the const variant of the `thread_local` macro
    #[test]
    fn const_nested_with() {
        shuttle::thread_local! {
            static LOCAL1: RefCell<usize> = const { RefCell::new(1) };
            static LOCAL2: RefCell<usize> = const { RefCell::new(2) };
        }

        check_dfs(
            || {
                LOCAL1.with(|local1| *local1.borrow_mut() = LOCAL2.with(|local2| *local2.borrow()));
            },
            None,
        );
    }

    #[test]
    fn multiple_accesses() {
        shuttle::thread_local! {
            static LOCAL: RefCell<usize> = RefCell::new(0);
        }

        fn increment() {
            LOCAL.with(|local| {
                *local.borrow_mut() += 1;
            });
        }

        fn check() {
            LOCAL.with(|local| {
                assert_eq!(*local.borrow(), 1);
            });
        }

        check_dfs(
            || {
                increment();
                check();
            },
            None,
        )
    }

    /// Thread-local destructors weren't being run for the main thread
    /// https://github.com/awslabs/shuttle/issues/86
    #[test]
    fn regression_86() {
        use core::cell::Cell;
        use shuttle::sync::*;
        let mu: &'static mut Mutex<usize> = Box::leak(Box::new(Mutex::new(0))); // a static_local here instead also works
        shuttle::thread_local! {
            static STASH: Cell<Option<MutexGuard<'_, usize>>> = Cell::new(None);
        }
        shuttle::check_random(
            || {
                shuttle::thread::spawn(|| {
                    STASH.with(|s| s.set(Some(mu.lock().unwrap())));
                });
                STASH.with(|s| s.set(Some(mu.lock().unwrap())));
            },
            100,
        );
    }
}

/// Test the common usage of park where a thread calls park in a loop waiting for a flag to be set.
#[test]
fn thread_park() {
    check_dfs(
        || {
            let shared_state = Arc::new(AtomicU8::new(0));
            let wakeup = Arc::new(AtomicBool::new(false));
            let thd = {
                let shared_state = Arc::clone(&shared_state);
                let wakeup = Arc::clone(&wakeup);
                thread::spawn(move || {
                    while !wakeup.load(Ordering::SeqCst) {
                        thread::park();
                    }
                    assert_eq!(shared_state.load(Ordering::SeqCst), 42);
                })
            };

            shared_state.store(42, Ordering::SeqCst);

            wakeup.store(true, Ordering::SeqCst);
            thd.thread().unpark();
            thd.join().unwrap();
        },
        Some(150), // We can't exhaust all orderings because of the infinite loop in the thread.
    )
}

// Test that shuttle explores schedulings where parked threads can be spuriously woken up.
// Threads should not rely on using park to accomplish synchronization.
#[test]
#[should_panic(expected = "spurious")]
fn thread_park_spuriously_wakeup() {
    check_dfs(
        || {
            let flag = Arc::new(AtomicBool::new(false));
            let thd = {
                let flag = Arc::clone(&flag);
                thread::spawn(move || {
                    thread::park();
                    assert!(flag.load(Ordering::SeqCst), "may not be true due to spurious wakeup");
                })
            };

            thread::yield_now(); // `flag` is `std::sync` and thus not visible to Shuttle, so we need to give an opportunity to switch
            flag.store(true, Ordering::SeqCst);
            thd.thread().unpark();
            thd.join().unwrap();
        },
        None,
    )
}

// Test that Shuttle will detect a deadlock and panic if all threads are blocked in `park`, even
// though `park` can spuriously wake, since spurious wakeups aren't guaranteed and programs should
// not rely on them in order to make forward progress.
#[test]
#[should_panic(expected = "deadlock")]
fn thread_park_deadlock() {
    check_dfs(
        || {
            let thd = thread::spawn(thread::park);
            thread::park();
            thd.join().unwrap();
        },
        None,
    )
}

// From the docs: "Because the token is initially absent, `unpark` followed by `park` will result in
// the second call returning immediately"
#[test]
fn thread_unpark_park() {
    check_dfs(
        || {
            thread::current().unpark();
            thread::park();
        },
        None,
    )
}

// Test that `unpark` is not cumulative: multiple calls to `unpark` will still only unblock the very
// next call to `park`.
#[test]
#[should_panic(expected = "deadlock")]
fn thread_unpark_not_cumulative() {
    check_dfs(
        || {
            thread::current().unpark();
            thread::current().unpark();
            thread::park();
            thread::park();
        },
        None,
    )
}

// Unparking a thread should not unconditionally unblock it (e.g., if it's blocked waiting on a lock
// rather than parked)
#[test]
fn thread_unpark_unblock() {
    check_dfs(
        || {
            let lock = Arc::new(Mutex::new(false));
            let condvar = Arc::new(Condvar::new());

            let reader = {
                let lock = Arc::clone(&lock);
                let condvar = Arc::clone(&condvar);
                thread::spawn(move || {
                    let mut guard = lock.lock().unwrap();
                    while !*guard {
                        guard = condvar.wait(guard).unwrap();
                    }
                })
            };

            let _writer = {
                let lock = Arc::clone(&lock);
                let condvar = Arc::clone(&condvar);
                thread::spawn(move || {
                    let mut guard = lock.lock().unwrap();
                    *guard = true;
                    condvar.notify_one();
                })
            };

            reader.thread().unpark();
        },
        None,
    )
}

// Calling `unpark` on a thread that has already been unparked should be a no-op
#[test]
fn thread_double_unpark() {
    let seen_unparks = Arc::new(std::sync::Mutex::new(HashSet::new()));
    let seen_unparks_clone = Arc::clone(&seen_unparks);

    check_dfs(
        move || {
            let unpark_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let parkee = {
                let seen_unparks = Arc::clone(&seen_unparks);
                let unpark_count = Arc::clone(&unpark_count);
                thread::spawn(move || {
                    thread::park();
                    let unpark_count = unpark_count.load(Ordering::SeqCst);
                    seen_unparks.lock().unwrap().insert(unpark_count);
                    // If this is 1 we know `unpark` will be uncalled again, so this won't deadlock
                    if unpark_count == 1 {
                        thread::park();
                    }
                })
            };

            thread::yield_now(); // `unpark_count` is `std::sync` and thus not visible to Shuttle, so we need to give an opportunity to switch
            unpark_count.fetch_add(1, Ordering::SeqCst);
            parkee.thread().unpark();
            unpark_count.fetch_add(1, Ordering::SeqCst);
            parkee.thread().unpark();
        },
        None,
    );

    let seen_unparks = Arc::try_unwrap(seen_unparks_clone).unwrap().into_inner().unwrap();
    // It's possible for a thread to see 0 unparks, if it spuriously wakes up from a call to `park`.
    assert_eq!(seen_unparks, HashSet::from([0, 1, 2]));
}

// Test that `unpark` won't unblock a thread for reasons other than `park`, even if the blocked
// thread had called `park` before (and possible spuriously woke up).
#[test]
fn thread_unpark_after_spurious_wakeup() {
    check_dfs(
        || {
            let shared_state = Arc::new(AtomicU8::new(0));
            let barrier = Arc::new(Barrier::new(2));

            let thd = {
                let shared_state = Arc::clone(&shared_state);
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    // Call `park`, which could possibly spuriously wake up.
                    thread::park();

                    // Wait on the barrier. If the main thread calls `unpark` after we've spuriously
                    // woken up from the `park` and starting waiting on the barrier, that shouldn't
                    // unblock this thread.
                    barrier.wait();
                    shared_state.store(1, Ordering::SeqCst);
                })
            };

            // It shouldn't be possible for this `unpark` to allow the thread to bypass waiting
            // on the barrier.
            thd.thread().unpark();
            assert_eq!(shared_state.load(Ordering::SeqCst), 0);

            barrier.wait();
            thd.join().unwrap();

            assert_eq!(shared_state.load(Ordering::SeqCst), 1);
        },
        None,
    )
}

#[test]
fn spawn_local_sanity() {
    check_dfs(
        || {
            let rc = Rc::new(0);
            shuttle::future::block_on(future::spawn_local(async { drop(rc) })).unwrap()
        },
        None,
    );
}

/// A thread that cannot run has not finished, in every schedule, and `is_finished` becomes true
/// once it has run. A loop around it needs a `yield_now`, because `is_finished` takes no scheduling
/// point of its own; a fair scheduler is needed for such a loop, as `check_dfs` would explore the
/// schedule that runs the yielding task again forever.
#[test]
fn thread_join_handle_is_finished() {
    check_dfs(
        || {
            let lock = Arc::new(Mutex::new(0));
            let guard = lock.lock().unwrap();
            let handle = {
                let lock = Arc::clone(&lock);
                thread::spawn(move || *lock.lock().unwrap() += 1)
            };

            assert!(!handle.is_finished());

            drop(guard);
            handle.join().unwrap();
            assert_eq!(*lock.lock().unwrap(), 1);
        },
        None,
    );

    check_random(
        || {
            let handle = thread::spawn(|| 7);
            while !handle.is_finished() {
                thread::yield_now();
            }
            assert_eq!(handle.join().unwrap(), 7);
        },
        20,
    );
}

/// `Builder::spawn_scoped` lends the thread a borrow, as `Scope::spawn` does, and gives it the
/// Builder's name and stack size.
#[test]
fn thread_builder_spawn_scoped() {
    check_dfs(
        || {
            let data = [1, 2, 3];
            let mut counted = 0;

            thread::scope(|scope| {
                let handle = thread::Builder::new()
                    .name("counter".into())
                    .stack_size(0x8000)
                    .spawn_scoped(scope, || data.len())
                    .unwrap();
                assert_eq!(handle.thread().name(), Some("counter"));
                assert!(!handle.is_finished());
                counted = handle.join().unwrap();
            });

            assert_eq!(counted, 3);
        },
        None,
    );
}

/// `Builder::spawn_unchecked` spawns a thread that borrows from the caller, which then has to keep
/// what it lends alive itself.
#[test]
fn thread_builder_spawn_unchecked() {
    check_dfs(
        || {
            let data = String::from("shuttle");
            let borrowed: &str = &data;

            // SAFETY: the handle is joined below, before `data` goes out of scope.
            let handle = unsafe { thread::Builder::new().spawn_unchecked(move || borrowed.len()) }.unwrap();

            assert_eq!(handle.join().unwrap(), 7);
        },
        None,
    );
}

/// `available_parallelism` reports the configured value, which is the same on every host, instead
/// of the host's processor count.
#[test]
fn thread_available_parallelism() {
    check_dfs(
        || {
            assert_eq!(thread::available_parallelism().unwrap().get(), 4);
            // Every task sees the same value, in every execution.
            thread::spawn(|| assert_eq!(thread::available_parallelism().unwrap().get(), 4))
                .join()
                .unwrap();
        },
        None,
    );

    let mut config = shuttle::Config::new();
    config.available_parallelism = std::num::NonZeroUsize::new(9).unwrap();
    let iterations = shuttle::Runner::new(shuttle::scheduler::DfsScheduler::new(None, false), config).run(|| {
        assert_eq!(thread::available_parallelism().unwrap().get(), 9);
    });
    assert_eq!(iterations, 1);
}

/// The deprecated millisecond waits behave like the functions that replaced them: `sleep_ms` takes
/// a single scheduling point, and `park_timeout_ms` parks.
#[test]
#[allow(deprecated)]
fn thread_deprecated_millisecond_waits() {
    check_dfs(
        || {
            let parked = thread::spawn(|| thread::park_timeout_ms(1));
            thread::sleep_ms(1);
            parked.thread().unpark();
            parked.join().unwrap();
        },
        None,
    );
}
