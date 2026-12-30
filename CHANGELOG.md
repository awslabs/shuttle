# Unreleased

* Expose `shuttle_engine::hint` as `shuttle_std::hint` so `spin_loop` yields to the Shuttle scheduler. (#331)

# 0.9.12 (December 11, 2026)

* Fix the false deadlocks of 0.9.11 when a poll takes a blocking lock. Since #478, a task's wake is consumed when its poll starts. 0.9.11 also consumed it when the poll of a `block_on` inside another poll started, and every blocking `Mutex::lock` and `RwLock` acquire inside a poll is such a `block_on`. So when a wake reached a task during a poll, and the poll then took a blocking lock, the lock's `block_on` consumed the wake. The outer poll returned `Pending`, the task slept, and Shuttle reported a deadlock that tokio can't have. Now only the task's outermost poll consumes its wake. (#481)

* A `block_on` that runs inside a poll, such as the one of a blocking `Mutex::lock` or `RwLock` acquire, now has a waker and a wake of its own, as a real executor's `block_on` does. Before, it shared the task's waker. So a wake of the outer future made Shuttle poll the `block_on`'s future again, also when nothing woke that future. shuttle-std's `block_on` now calls shuttle-engine's, so it gets the same change. (#481)

* `thread::yield_now` and `hint::spin_loop` no longer wake the current task, as in std. Before, a future that called one of them in its poll was polled again after it returned `Pending`, also when nothing woke it. The tokio wrapper's oneshot `send` and an elapsed `Sleep` call `yield_now`. (#481)

  The extra polls that the last two changes remove hid lost wakeups like the one of #477. Tokio never polls such a future again, so a test that passed only because of an extra poll now fails with a deadlock. Schedules that were recorded with an earlier version can fail to replay.

* Publish `shuttle` 0.9.12, `shuttle-engine` 0.1.10 and `shuttle-std` 0.1.7. `shuttle-std` requires `shuttle-engine` 0.1.10, because its `block_on` and `yield_now` now call the engine's. `shuttle` requires both. The other crates have only new tests since 0.9.11. Their published requirements on `shuttle` and `shuttle-engine` take the new versions, so they get the fixes without a new release.

# 0.9.11 (December 1, 2026)

* The default task stack is now 2 MiB, the stack of a thread from `std::thread::spawn` and of tokio's worker threads. It was 60 KiB, so a task that built a large value on its stack died with SIGSEGV and no panic message. The stack is reserved address space, and a task uses only the pages it touches. The shuttle-tokio test macro no longer sets its own 960 KiB. (#461)

* A task's wake is now consumed when its poll starts, as in tokio. Before, a wake that came before the poll still counted when the poll returned `Pending`, so the task got one more poll. That extra poll hid lost wakeups where a future is woken, polled, and then becomes ready with no further wake: tokio never polls it again, and such a test now fails with a deadlock. Schedules that were recorded with an earlier version can fail to replay. (#478)

* Fix four bugs at the end of `thread::scope`. The last scoped thread woke the scope's owner wherever it was blocked, so a `join` of another thread or the end of an inner scope could return too early (#449). A scope ended before a thread dropped a result that nobody joined, and that result can borrow from the scope (#448). The end of a scope now joins the vector clocks of its threads, as a `join` does. When the scope's function panics, `scope` now waits for its threads before it resumes the panic, as std does. A scope with a forgotten handle, or with a thread that waits for the panicking owner, now waits forever, which Shuttle reports as a deadlock, as std's scope would hang. (#451)

* Take a scheduling point before the drop of a std mpsc `Receiver`, or of the last `Sender` or `SyncSender`, disconnects the channel while the other side still exists. Before, the drop ran in the same step as the thread's previous operation, so a receiver never saw `Empty` between a sender's last `send` and its drop. (#420)

* shuttle-std's `RwLock::try_read` no longer loses a permit when it fails because the task already holds a read guard. Before, no writer could take the lock after that, and Shuttle reported a false deadlock. (#466)

* shuttle-std's `RwLock<T>` is now `Sync` only when `T: Send + Sync`, as std's is. It was `Sync` for any `T: Send`, so a `static RwLock<Cell<u64>>` compiled and let two tests that run at the same time share a `&Cell<u64>` across OS threads. Code that relied on the old bound doesn't compile with std's `RwLock` either. (#465)

* Add `is_poisoned` to shuttle-std's `Mutex` and `RwLock`, as in std. (#426)

* `shuttle-tokio`:

  * The timeouts that `trigger_timeouts` expires now last only until the end of the execution. They were kept in a thread-local, so a trigger that an execution didn't clear also expired timeouts in every later execution, and a failing schedule could pass when replayed on its own. (#421)
  * `watch` takes one scheduling point per wait in `changed`, `wait_for` and `Sender::closed`, instead of up to four, and none to wake the waiters. The drop of the last `Sender` or `Receiver` outside an execution no longer panics. (#414)
  * Fix undefined behavior from safe code in `OwnedRwLockWriteGuard::downgrade`: a `tracing` subscriber that panicked on its trace event caused a use after free and a double drop of the lock's `Arc`. (#468)
  * Fix undefined behavior from safe code in `OnceCell::get_or_init` and `get_or_try_init`: after a cancelled initializer closed the semaphore outside an execution, they returned a reference into the empty cell. They now panic instead. (#469)
  * Add `rwlock()` to `OwnedRwLockReadGuard` and `OwnedRwLockWriteGuard`, as in tokio. (#417)

* `deterministic_collections`: deserializing a `HashMap` or `HashSet` now uses the deterministic hasher, so the same input gives the same iteration order. (#416)

* Add the `shuttle-enabler` crate. Its `shuttle` feature turns on the `shuttle` feature of every wrapper crate, and the `deterministic` feature of `determinizable_collections`, so a crate that uses several wrappers names one feature instead of listing each wrapper. (#325)

* Publish `shuttle` 0.9.11, `shuttle-engine` 0.1.9, `shuttle-std` 0.1.6, `shuttle-tokio-impl-inner` 0.1.8, `deterministic_collections` 0.1.1 and `shuttle-enabler` 0.1.0. `shuttle-std` requires `shuttle-engine` 0.1.9 for the wake change. `shuttle-tokio-impl-inner` requires it for the 2 MiB default, because its test macro no longer sets a stack size. `shuttle-schedulers` 0.1.1 and the other wrappers are unchanged. `shuttle-tokio-impl` 0.1.2 and `shuttle-tokio` 1.0.0 take inner as `^0.1.5`, and `dashmap` and `determinizable_collections` take `deterministic_collections` as `^0.1.0`, so they get the fixes without a new release.

# 0.9.10 (November 4, 2026)

* A task now returns its continuation, and with it its stack, to the continuation pool as soon as it finishes, instead of keeping it until execution teardown, so a task spawned later in the same execution reuses it. The stack memory an execution uses therefore grows with the number of tasks alive at the same time rather than with the number of tasks it has ever spawned, which is what made long-running, spawn-heavy executions impractical. Spawning and joining 30,000 threads one after the other in a single execution went from 152 MB resident and 1.9 GB of mapped stacks to 29 MB and 42 MB (release build, without vector clocks, Linux x86-64). Before this change the same program could not get much further: at 33,000 threads it ran out of memory mappings (each stack takes two, and Linux allows 65,530 by default), and the test died in `DefaultStack::new` with `Cannot allocate memory`. It now reaches 50,000 threads at 47 MB.

  A task gives up only what it cannot use again once it has finished: its stack, and any backtrace captured while it was blocked. Everything whose destructor runs user code — its spans, its tag and its task-local values — is still dropped by execution teardown, as the task, exactly as before, so nothing of the user's runs any earlier than it used to and a finished task's `step` span still closes at the end of the execution. Everything that can be asked about a finished task is unchanged. Each finished task still keeps its record until the execution ends, which under the `vector-clocks` feature includes its clock, so a spawn-heavy execution is still quadratic in memory with that feature on.

* Fix a thread spawned with `thread::Builder::stack_size` sometimes running on, and overflowing, a smaller stack than it asked for. The pool reused whichever continuation came first, whatever stack size it had been created with, so a thread could be handed a smaller stack that another task had freed — for instance when threads with different stack sizes were spawned in a different order than in a previous execution, since the pool outlives each execution. The pool now reuses the smallest continuation whose stack is at least as large as the one requested. Reusing stacks within an execution, as above, would have made this much easier to hit. Taking the smallest rather than the first that fits also keeps the pool from growing: handing a large stack to a task that asked for a small one would leave the next large request with nothing to reuse, so the pool would accumulate more large stacks than the execution ever needs at once.

* Performance: a thread exiting no longer looks at every task the execution has created, only at the unfinished ones, so its cost no longer grows with the number of threads that finished before it. Together with the stack reuse above, spawning and joining 30,000 threads one after the other in a single execution takes 0.05 s instead of 0.67 s.

* Take a scheduling point before an `Acquire` of a `BatchSemaphore` that is dropped before it completes leaves the semaphore, when it is queued or holds the reservation. Such an `Acquire` is still visible to other tasks: a release grants it permits ahead of later requests on a strictly fair semaphore, and on an unfair one no other request can take a permit while it holds the reservation. The drop ran in the same step as the task's previous operation, so Shuttle missed the interleavings in which a release or a `try_acquire` sees the `Acquire` still there. This happens whenever a `select!`, a timeout or an abort cancels a blocked acquire, including the tokio wrapper's `Semaphore` acquires and its bounded mpsc `send` and `reserve`. Add `runtime::thread::switch_if_not_stopping`, and make `BatchSemaphore::release_no_scheduling_point` public, for primitives whose release is part of an operation that has already taken its scheduling point. (#412, #407)

* `shuttle-tokio`: add the scheduling points that were missing from `Notify`, `mpsc`, `oneshot`, `watch` and `OnceCell` (#262). In each of the operations below, the access to the primitive's state ran in the same step as the task's previous operation, so Shuttle never ran another task between the two and missed the bugs that need such an interleaving; for example, a waiter that read `true` from a flag that the notifier stored right before `notify_one` always found a permit stored. Each now takes one scheduling point before the access:

  * `Notify`: `notify_one`, `notify_waiters`, `enable()`, a `poll` of a `Notified` that does not follow a wake-up, and the drop of a `Notified` that has not completed. `Notify` now wakes its waiters through the `futures` oneshot directly, so it takes no further scheduling points inside these. (#404, #410)
  * `mpsc`: `UnboundedSender::send`, `Permit::send` and `OwnedPermit::send`, and the drop of the last sender. Each send now pushes its message and releases the receiver's permit in the same step: before, a receiver could run between the two, see the message in `len()` and get `Empty` from `try_recv()`. The drop of the last sender now closes the channel in the same step as it drops the sender count to zero, so `is_closed()` returns `true` once `recv` has returned `None`, and it no longer panics when the sender is dropped outside of an execution. The number of scheduling points per operation stays the same. (#407)
  * `oneshot`: `Receiver::poll` (before the poll, not after a `Ready` one), `Sender::closed`, `Sender::poll_closed`, the drop of a `Sender` that did not send and the drop of a `Receiver`. (#410)
  * `watch`: `Sender::send`, `Sender::subscribe`, the drops of the last `Sender` and of the last `Receiver`, and the reads of `changed`, `wait_for` and `Sender::closed` after they register for a notification. (#411)
  * `OnceCell`: the store of the value that the initializer of `get_or_init` or `get_or_try_init` returns. (#413)

  The drops skip their scheduling point outside of an execution and after the execution stops. Query methods such as `is_closed`, `len`, `receiver_count` and `has_changed` still take none. These scheduling points add schedules to explore, so exhaustive tests of code that uses these primitives can take longer. The drop of a `Notified` that `notify_one` picked now also passes the notification on while its task unwinds a caught panic.

* Publish `shuttle` 0.9.10, `shuttle-engine` 0.1.8 and `shuttle-tokio-impl-inner` 0.1.7. `shuttle-tokio-impl-inner` requires `shuttle-engine` 0.1.8, for `switch_if_not_stopping` and the public `release_no_scheduling_point`, and `shuttle` requires it for the fixes above. `shuttle-std` 0.1.5 and `shuttle-schedulers` 0.1.1 are unchanged; they take `shuttle-engine` as `^0.1.7` and `^0.1.1`, so they build against 0.1.8 as they stand. The already-published `shuttle-tokio-impl` 0.1.2 and `shuttle-tokio` 1.0.0 require inner as `^0.1.5` and re-export it with a glob, so they pick up the fixes without being republished.

# 0.9.9 (October 28, 2026)

* Fix locks and channels when a panic is caught with `catch_unwind` and the execution goes on. A `Mutex` or `RwLock` guard dropped while its task panicked closed the lock's semaphore and dropped its waiters without waking them, so a task waiting for the lock was never woken and Shuttle reported a deadlock that std doesn't have; `lock()` could also panic on an `unwrap` instead of returning a `PoisonError` if another task panicked between its `is_closed()` check and its acquire, and `into_inner()` on a poisoned lock panicked. A release while panicking is now an ordinary release that hands the lock to the next waiter, and the inner `std::sync` lock reports poisoning, as in std. More generally, Shuttle's own `Drop` handlers now do their bookkeeping while a task unwinds, so that, for example, a channel `Sender` dropped during a caught panic disconnects the channel and its receiver does not wait forever. `ExecutionState::should_stop` now returns `true` only when the execution is being abandoned or there is no execution state to update, not whenever the current thread is panicking. The tokio wrapper's primitives built on `BatchSemaphore` get the same behavior, which matches tokio's. (#401)

* Model the atomics' `fetch_update` as std does, with a `compare_exchange_weak` loop, instead of running the callback inside a single step. A callback that accessed another sync primitive introduced a scheduling point between the load and the store, so a concurrent write could be lost; the callback now runs again on the new value, as in std. Add `update` and `try_update` to the atomic types, which std added in Rust 1.95. `fetch_update` is kept and not marked deprecated. (#405)

* Add `AtomicBool::fetch_not`, which std added in Rust 1.81, and the `AtomicPtr` methods that std added in Rust 1.91: `fetch_ptr_add`, `fetch_ptr_sub`, `fetch_byte_add`, `fetch_byte_sub`, `fetch_or`, `fetch_and` and `fetch_xor`, and its `fmt::Pointer` impl. The bitwise operations keep the pointer's provenance, as in std. (#408)

* `shuttle-tokio`: when a `Notified` that `notify_one` picked is dropped before it completes (for example by a `select!` that completes another branch), the notification is now passed on to another waiter, or stored as a permit if there is none, as in tokio. It used to be lost, so another waiter could wait forever and Shuttle reported a deadlock that tokio does not have. (#402)

* Publish `shuttle` 0.9.9, `shuttle-engine` 0.1.7, `shuttle-std` 0.1.5 and `shuttle-tokio-impl-inner` 0.1.6. `shuttle-std` requires `shuttle-engine` 0.1.7, since its locks rely on a release while panicking no longer closing the semaphore, and `shuttle` requires both. `shuttle-schedulers` is unchanged at 0.1.1; it takes `shuttle-engine` as `^0.1.1`, so it builds against 0.1.7 as it stands. The already-published `shuttle-tokio-impl` 0.1.2 and `shuttle-tokio` 1.0.0 require inner as `^0.1.5` and re-export it with a glob, so they pick up the `Notify` fix without being republished.

# 0.9.8 (October 20, 2026)

* Fix `shuttle-parking_lot`'s `RwLock` blocking plain readers when a second upgradable reader waits behind an existing upgradable read. Upgradable reads use the new `BatchSemaphore::acquire_bypassable`, so `read` and `try_read` can take available permits while the second upgradable read waits. (#400)

* Publish `shuttle-engine` 0.1.6, `shuttle` 0.9.8 and `shuttle-parking_lot-impl` 0.1.3. `shuttle` now requires `shuttle-engine` 0.1.6, and the parking_lot implementation requires `shuttle` 0.9.8 or later, so updating the implementation also brings in the new semaphore API. `shuttle-parking_lot` stays at 0.12.5 and picks up the fix through its existing `^0.1.0` implementation dependency.

# 0.9.7 (October 14, 2026)

* Implement `task_local!` in `shuttle-tokio`, with `task::LocalKey` and `task::futures::TaskLocalFuture`. `shuttle-tokio` used to re-export tokio's, which keeps a scope's value in a thread-local that every Shuttle task shares, so tasks saw each other's values. Each task now sees only the values of its own scopes, as in tokio, so a test that read a task-local outside of its own scope, such as in a task spawned from inside one, no longer passes by accident. Requires `shuttle` 0.9.7. (#380)

* Add `current::try_get_current_task`, a non-panicking `get_current_task` for `Drop` handlers and `tracing` subscribers. It returns `None` outside of an execution and while Shuttle updates its own state. (#380)

* `shuttle::thread::LocalKey<T>` is now `UnwindSafe` and `RefUnwindSafe` for every `T`, like `std::thread::LocalKey`. It used to take both from `T`, so a type that held a reference to a key, such as `shuttle-tokio`'s `task::LocalKey`, was not `UnwindSafe` if the key's value was a `RefCell`. (#380)

* `shuttle-tokio`'s `task::try_id` no longer panics outside of a Shuttle execution or while Shuttle updates its own state, as tokio's never panics. It returns `None` in both, even in a task, as in a `tracing` subscriber that handles some of Shuttle's own events, where tokio's would return the task. (#380)

* A future task that finishes now drops its future before its thread-locals, as an aborted one already did, so that the destructors of futures it still owns, such as the one inside a `timeout` that fired, can use them. A `shuttle-tokio` `task_local!` scope held that way is now dropped with its value set, as in tokio. Likewise, the output of a detached future task, and what a thread returns once its `JoinHandle` is gone, are now dropped before the task's thread-locals, as std drops a thread's, so that their destructors can use them. (#380)

* Fix a stack overflow when the filter of a global `tracing` subscriber at TRACE level calls into Shuttle, for example to read a `shuttle-tokio` task-local. `ExecutionState::try_with` asked whether its event was enabled, which runs the filters, before it set the flag that stops an access from inside the event's handling from emitting it again. (#380)

* Fix a "cannot reinitialize a storage slot" panic on the first use of a `thread_local!` in a thread, when the key was used again while its slot was being created: by its initializer, or by a `tracing` subscriber of the TRACE event that Shuttle emits there. The slot created in between is kept. (#380)

* Publish `shuttle` 0.9.7, `shuttle-engine` 0.1.5 and `shuttle-std` 0.1.4, which between them have the changes to Shuttle above, and `shuttle-tokio-impl-inner` 0.1.5 and `shuttle-tokio-impl` 0.1.2, which have the new `task_local!`. `shuttle-std` requires `shuttle-engine` 0.1.5, and `shuttle` requires both, so that upgrading to 0.9.7 brings the fixes with it. `shuttle-engine` 0.1.5 still works with the `thread_local!` of older `shuttle`s, as `LocalKey`'s fields are unchanged. `shuttle-schedulers` is unchanged at 0.1.1; it takes `shuttle-engine` as `^0.1.1`, so it builds against 0.1.5 as it stands. Inner requires `shuttle` 0.9.7, which has `current::try_get_current_task`, and `shuttle-engine` 0.1.5, and impl requires inner 0.1.5. Inner stays a 0.1 release, so that crates that take it as `^0.1`, as `dial9-core` does, share it with `shuttle-tokio`. But it changes what `task::futures::TaskLocalFuture` is, from tokio's type to its own, and impl 0.1.1 re-exports tokio's `task_local!` over the glob re-export of inner. So if inner is updated on its own, with `cargo update -p shuttle-tokio-impl-inner` say, `task_local!` is still tokio's, and code that names `TaskLocalFuture` fails to compile. Update `shuttle-tokio-impl` to 0.1.2 as well then, as a plain `cargo update` does.

# tokio wrappers, `shuttle-tokio-impl-inner` 0.1.4 (October 12, 2026)

Published `shuttle-tokio-impl-inner` 0.1.4. Like 0.1.3, it requires `shuttle` 0.9.2 or later and `shuttle-engine` `^0.1.4`, and the already-published `shuttle-tokio-impl` 0.1.1 and `shuttle-tokio` 1.0.0 pick it up without being republished. The `shuttle` crate is unchanged at 0.9.6.

* `shuttle-tokio`: `Notify::notify_waiters()` no longer discards a permit that `notify_one()` stored. tokio's `notify_waiters()` notifies only the waiters registered when it is called and leaves a stored permit in place, so a later `notified()` takes it and completes at once. Shuttle cleared the permit, so that `notified()` waited forever, and Shuttle reported a deadlock that tokio cannot have. (#391)

# tokio wrappers, `shuttle-tokio-impl-inner` 0.1.3 (October 12, 2026)

Published `shuttle-tokio-impl-inner` 0.1.3. The already-published `shuttle-tokio-impl` 0.1.1 and `shuttle-tokio` 1.0.0 both require it as `^0.1.1` and re-export it with a glob, so they pick these changes up without being republished. `shuttle-tokio-impl-inner` now depends on `shuttle-engine` directly, as `^0.1.4`, and requires `shuttle` 0.9.2 or later, the first `shuttle` built on `shuttle-engine`. With 0.9.0 or 0.9.1, `shuttle-engine` would be a second engine that never runs, and `notified()` would panic, so projects on those versions stay on 0.1.2. With `shuttle` 0.9.2 to 0.9.5, upgrading brings `shuttle-engine` 0.1.4 along. The `shuttle` crate is unchanged at 0.9.6.

* `shuttle-tokio`: `Notify::notified()` is now a scheduling point, so Shuttle finds the classic `Notify` lost wakeup. `notified()` registers the waiter that `notify_waiters()` notifies, but no other task could run between that registration and the task's previous operation. So Shuttle never ran a notifier between a check of a condition and the `notified()` after it, where a notifier that sets the condition and calls `notify_waiters()` finds no waiter, and on tokio the waiter then waits forever. Each `notified()` call now takes a step, so schedules saved before this change may not replay. (#389)

# 0.9.6 (October 9, 2026)

* Fix a stack overflow when a global `tracing` subscriber at TRACE level calls into Shuttle while it handles an event, for example to call `current::clock()`. Every access to the execution state emits a TRACE event, so the subscriber's own access emitted another event, which called the subscriber again, and so on until the stack overflowed, and the failure report and persisted schedule were lost with the process. Accesses made while that event is being handled no longer emit it. (#382)

* Execution teardown no longer panics or aborts when destructors use Shuttle. When an execution ends, Shuttle drops the tasks that have not finished, so the destructors of everything they own run then. Almost every Shuttle operation panicked in those destructors, because it looked up the running task and there was none; the panic came from a destructor, so the process aborted, and the failure report was lost with it. Among them were `Mutex::lock` and `try_lock` (and the tokio wrapper's), `RwLock`, `BatchSemaphore::try_acquire`, atomics, channel sends, spawning, `thread::current` and `block_on`. (0.9.5 made `current::clock()` safe, but the operations that use the clock still looked up the running task right after it.) (#381)

  Teardown now drops each unfinished task as if the execution had cancelled it as it ended, and while it does, that task is the current task: destructors can use Shuttle as the task could, and what they do is attributed to it. A task that never ran drops its function, and a future task that is parked between polls drops its future, the way an async runtime drops its tasks' futures when it shuts down, each on the task's own stack. So a destructor that blocks, on a lock that another unfinished task holds say, waits until teardown has dropped that task, and one that yields lets the others run. A future task that stopped in the middle of `poll` has its stack unwound once no other task can make progress. Its destructors can use Shuttle too, but cannot wait: one that blocks or panics while the stack unwinds aborts the process, as any panic during unwinding does. A task that catches the unwind is unwound again at its next scheduling point. Teardown runs the tasks in a fixed order, without the scheduler, and doesn't extend the schedule, so it is the same when the schedule is replayed. A destructor that panics fails the test like any other panic, with the schedule persisted. So do destructors that block with nothing left to wake them, which is reported like a deadlock, and a destructor that exceeds the step bound, which counts their scheduling points too. Task-local values, tags and the tasks' spans are dropped as their task, and the execution's statics last, as if by the main thread, once no task is left that could still use them. A lock that a task holds when teardown unwinds its stack is released and not poisoned, and condition variables, barriers and channels forget a task that teardown unwinds while it waits on them. A task that teardown drops is finished, and awaiting its `JoinHandle` returns `JoinError::Cancelled`.

  A parked future is dropped rather than unwound now, so `std::thread::panicking()` is false in its destructors, and checks that are skipped while panicking now run. A tokio-test `Mock` with data left to read, say, now fails the test.

  A failed execution is now torn down too, before its failure is raised; until now, its task-local values and statics were dropped while the failure unwound, when Shuttle was no longer there to call into. It still leaks its tasks' stacks, like a stopped execution, and with them the futures of its parked future tasks, and the functions of its tasks that never ran, unless `UngracefulShutdownConfig::continuation_function_behavior` is `Drop`. Its task-local values and statics are dropped. While a stopped or failed execution is torn down, `ExecutionState::should_stop()` is true, so Shuttle's own destructors skip their bookkeeping, and panics are ignored: a stopped execution doesn't fail, and a failed one reports its original failure.

* Fix a lost panic: a detached task that panicked and switched out while unwinding, to release a lock say, could be dropped at the end of the execution before it finished unwinding. The panic was swallowed, and the thread stayed in a panicking state, which changed how later executions behaved. The execution now waits for a task that is unwinding a panic, even if it is detached, also if it resumed the panic with `std::panic::resume_unwind`, as the tokio wrapper's `watch::Sender::send_modify` does. A stopped execution lets such a task finish unwinding as it is torn down, but no further than catching the panic, so that the panic fails the test. A task whose unwind blocks then, on a lock that a task that no longer runs holds say, fails the test too, and its stack is leaked, which leaves the thread panicking. Tasks share the OS thread, so a task that panics while another task is unwinding a panic can't tell its panic from the other one: if it is still unwinding when the execution ends, that fails the test, and its stack is leaked too. (#381)

* Fix a use after free when a stopped execution's scoped threads never ran: their functions, which borrow from their parent's stack, were dropped after that stack was freed. (#381)

* A panic out of the executor, such as a scheduler's when a replayed schedule doesn't fit the test, no longer skips execution teardown, which aborted the process if a destructor then used Shuttle. (#381)

* `BatchSemaphore`: a task that takes a permit of an unfair semaphore while an `Acquire` of its own is still queued on it is no longer blocked by that `Acquire`. Waking a waker of a task of another execution no longer panics. (#381)

* Add `BatchSemaphore::acquire_reserving`, for unfair semaphores. The request holds nothing and waits like an `acquire` until `min_permits` permits are available, and then reserves the semaphore in the same step: from then on no other request can take a permit, and the request takes its `num_permits` as soon as that many are available. The reservation ends when the request is granted or its future is dropped, and while it lasts, `available_permits` is zero. It models a lock that holds back new requests before it holds everything it asked for, such as a `parking_lot` `RwLock` writer, which sets `WRITER_BIT` and then waits for the readers to leave. `BatchSemaphore::upgrade` on an unfair semaphore now reserves the semaphore too, as soon as no other request holds the reservation, so that nothing can overtake it while it waits for the tasks that hold permits. (#374)

* Publish `shuttle-engine` 0.1.4 and `shuttle-std` 0.1.3, which between them have all of the changes above. `shuttle-std` now requires `shuttle-engine` 0.1.4, whose teardown support it uses. `shuttle-schedulers` is unchanged at 0.1.1; it takes `shuttle-engine` as `^0.1.1`, so it builds against 0.1.4 as it stands. `shuttle`'s own source is unchanged too; it now requires `shuttle-engine` 0.1.4 and `shuttle-std` 0.1.3, so that upgrading to 0.9.6 brings the fixes with it. No wrapper is republished; they get these fixes through `shuttle`.

# 0.9.5 (September 30, 2026)

* Fix a process abort when a `Drop` handler touches a modelled `Mutex`, `RwLock` or semaphore outside a running task. Every `BatchSemaphore` operation looks up the running task's vector clock, and `current::clock()` panicked when there was no running task, when `ExecutionState` was already borrowed, or outside a Shuttle execution. The first case is reached whenever `ExecutionState::cleanup` force-unwinds a task that was still parked when the execution ended, for example after an ordinary test failure. The panic came from a destructor, so the process aborted, and the failure report and persisted schedule were lost with it. `current::clock()` now returns an empty clock in all three cases: an operation that belongs to no task has no causality to record. (#357)

* Fix spans leaking on the thread's entered-span stack while any thread in the process holds a scoped default subscriber, such as one installed with `tracing::subscriber::set_default` by a concurrently running test. Shuttle exited a task's spans by calling `Span::current()` inside `tracing::dispatcher::get_default`, where it returns `Span::none()` while a scoped default exists anywhere in the process, so it exited nothing but still entered the execution's span. Every scheduling step leaked one entry and every `Runner::run` another: a span entered before a context switch was no longer current after it, and once the leaked spans had closed, a later `Span::current()` panicked with `tried to clone a span (Id(..)) that already closed`. Spans are now exited and entered through `Span::with_subscriber`. (#359)

* A task's default `tracing` dispatcher is now saved and restored across context switches, like its span stack. The default dispatcher is per OS thread and every task runs on the same one, so a task that yielded inside `tracing::dispatcher::with_default` left its dispatcher installed while the scheduler and every other task ran: their events went to that dispatcher instead of the test's subscriber, and the task's spans stayed entered, so later events were attributed to the wrong task. If the execution was stopped or panicked while such a task was switched out, the task's default stayed installed after the execution ended too. Shuttle only parks a task's default when it may differ from the execution's, so runs without a scoped default subscriber skip it. (#359)

* Deadlock reports now print blocked tasks' backtraces (captured when `SHUTTLE_CAPTURE_BACKTRACE` is set) with `Display`, in the numbered layout panics use under `RUST_BACKTRACE=1`, instead of with `{:#?}`, which printed one `Debug` record per frame wrapped in `Some(Backtrace [ .. ])`. A task without a captured backtrace prints `<not captured>`. Output without `SHUTTLE_CAPTURE_BACKTRACE` is unchanged. (#360)

* Publish `shuttle-engine` 0.1.3, which has all of the changes above. `shuttle-std` and `shuttle-schedulers` are unchanged at 0.1.2 and 0.1.1; they take `shuttle-engine` as `^0.1.2` and `^0.1.1`, so they build against 0.1.3 as they stand. `shuttle`'s own source is unchanged too; it now requires `shuttle-engine` 0.1.3, so that upgrading to 0.9.5 brings the fixes with it.

# 0.9.4 (September 21, 2026)

* Fix `shuttle-parking_lot`'s upgradable read locks letting a writer in part-way through an upgrade. `RwLockUpgradableReadGuard::upgrade` released the permits it held before taking the rest, so a writer already blocked on the lock was granted it first by the strictly fair semaphore: the value an upgradable reader had just read could change underneath it before its own upgrade completed. Real `parking_lot` guarantees the opposite — it swaps `ONE_READER | UPGRADABLE_BIT` for `WRITER_BIT` in a single atomic step and then waits only for existing readers to drain — and that guarantee is the reason to use an upgradable read at all. The lock is now modelled as permit counts on a single semaphore (shared takes 1, upgradable a strict majority, exclusive all of them), which keeps every transition between the three states atomic. Two further consequences of the old two-semaphore model are fixed along with it: `try_upgrade` no longer fails spuriously when a writer is merely queued, and `downgrade_to_upgradable` no longer deadlocks against a task that is waiting to take an upgradable read. (#351)

* `BatchSemaphore::upgrade` now keeps the permits it already holds and acquires only the missing ones, with priority over queued waiters, instead of releasing its permits and re-acquiring the full count from the back of the queue. An upgrade therefore blocks only on tasks that *currently hold* permits, and cannot be overtaken by a waiter that arrived first. `BatchSemaphore::try_upgrade` is added as the non-blocking counterpart. (#351)

* Fix a process abort when the portfolio runner aborts the remaining executions after finding a counterexample. The drop handlers of the aborted execution then ran in the context of a stopped execution, and any that touched a Shuttle primitive panicked from a drop. A stopped execution now leaks its state on the way out, as a panicking one already did. (#346)

* Performance: `BatchSemaphore` no longer takes a `std::sync::Mutex` in a release-mode assertion on every `Acquire` poll, and allocates its `Waiter` only when an acquire actually blocks. Uncontended synchronization operations (`Mutex`, `RwLock`, `Semaphore`, channels) are 43-50% faster. (#321)

* Performance: `backtrace_enabled` no longer reads the environment on every call. It is called from `Task::block` and `Task::sleep`, so on every block and every `Poll::Pending`, and `std::env::var` takes a lock on the environment and allocates. Lock-heavy workloads are 9-12% faster. (#322)

* Better instrument backtraces for blocked futures. (#215)

* Fix the `annotation` feature. (#334)

* Publish `shuttle-engine`, `shuttle-std` and `shuttle-parking_lot-impl` 0.1.2. `shuttle-schedulers` is unchanged at 0.1.1; it takes `shuttle-engine` as `^0.1.1`, so it builds against 0.1.2 as it stands. `shuttle-parking_lot` itself stays at 0.12.5, mirroring the `parking_lot` version it wraps: it requires the impl as `^0.1.0` and re-exports it with a glob, so it picks the `RwLock` fix up without being republished. The impl now requires `shuttle >=0.9.4`, since the fix is built on the new `BatchSemaphore::upgrade`.

# tokio wrappers (September 6, 2026)

Published `shuttle-tokio-impl-inner` 0.1.2. The already-published `shuttle-tokio-impl` 0.1.1 and `shuttle-tokio` 1.0.0 both require it as `^0.1.1` and re-export it with a glob, so they pick these changes up without being republished. The `shuttle` crate is unchanged at 0.9.3.

* Implement the `mpsc` reservation APIs in `shuttle-tokio`: `Sender::{reserve, try_reserve, reserve_owned, try_reserve_owned}`, `Permit::send` and `OwnedPermit::{send, release, same_channel, same_channel_as_sender}`. `reserve` and `reserve_owned` previously panicked with `unimplemented!()` and the rest were missing. An unused permit returns its capacity to the channel when dropped. Note that `Permit` has gained a lifetime parameter (`Permit<'a, T>`) to match tokio; this is a breaking change in principle, but the only way to obtain a `Permit` used to panic. `reserve_many`/`try_reserve_many` and `PermitIterator` are still unimplemented. (#339)
* Implement `mpsc::Receiver::poll_recv` in `shuttle-tokio`. (#319)

# tokio wrappers (September 4, 2026)

Published `shuttle-tokio` 0.1.1 and 1.0.0, `shuttle-tokio-impl` 0.1.1, `shuttle-tokio-impl-inner` 0.1.1, and `shuttle-tokio-retry` 0.3.0 and `shuttle-tokio-retry-impl` 0.1.0 for the first time. The `shuttle` crate is unchanged at 0.9.3.

* `shuttle-tokio`'s `full` feature now matches tokio's, and tokio's remaining features (including its implicit optional-dependency features) are mirrored as pass-throughs, so switching a crate from `tokio` to `shuttle-tokio` no longer breaks on an unknown feature. (#335, #337)
* `shuttle-tokio` is now versioned 1.0.0, so that it mirrors the version of the crate it wraps like every other wrapper does and a downstream crate can depend on it with the same `version = "1"` requirement it would have used for `tokio`. The 0.1 line is unchanged and still resolves to 0.1.1; moving to the 1.x line is opt-in. (#327)
* Add a `tokio-retry` wrapper, `shuttle-tokio-retry`. (#275)

# 0.9.3 (August 19, 2026)

* Fix `BatchSemaphore` waking the wrong task when an `Acquire` future is polled by a task other than the one that created it (the motivating case is an in-flight acquire cached inside a longer-lived object, such as a tokio `Receiver` that is moved between tasks). Waiters left behind by a cancelled `Acquire` whose task has since finished are now also treated as stale instead of consuming permits or blocking a finished task. (#317)
* Performance: `schedule` no longer iterates over tasks that have already finished. This does not change scheduling decisions. (#318)
* Add READMEs for `shuttle-engine`, `shuttle-schedulers`, `shuttle-std` and the wrapper crates. Make `shuttle-async-stream-impl` publishable. (#315)
* Fix doc comment paths that got broken in the crate refactoring.
* Publish `shuttle-engine`, `shuttle-schedulers` and `shuttle-std` 0.1.1.

# 0.9.2 (August 6, 2026)

* Add support for 128-bit atomics (`AtomicI128`/`AtomicU128`) (#299)
* Implement `Display` for `TaskId` to match tokio's `task::Id` (#307)
* Add support for task abort (#278)
* Refactor the `shuttle` crate into separate internal crates: `shuttle-engine` (core runtime and the `Scheduler` trait), `shuttle-schedulers` (built-in schedulers and `check`/`replay` helpers), and `shuttle-std` (the `std` replacement primitives) (#286, #290, #292, #294). This is an internal reorganization and does not change the `shuttle` public API.
* Publish `shuttle-std`, `shuttle-schedulers` and `shuttle-engine`.

# 0.9.1 (Apr 19, 2026)

* Readd README that was lost in refactoring. (#276)

# 0.9.0 (Apr 19, 2026)

* Fix: `JoinHandle<T>` is now `Send` and `Sync` even if `T` is not.
* Gate vector clocks behind the `vector-clocks` feature flag. (#187)
* Fix: `Once` can now be moved (#188 and #208)
* Various performance improvements (#191, #211)
* `std::sync::{LockResult, PoisonError, TryLockError, TryLockResult}` are now exported from `shuttle::sync` (#198)
* Task names are now logged in the step span (#206)
* Task backtraces are now printed on deadlock if the SHUTTLE_BACKTRACE environment variable is set (#205, #213)
* Spawn events are now traced at `DEBUG` (down from `INFO`) (#211)
* Stable resource ids (#207)
* `UniformRandomWalk` scheduler added (#200)
* Panic path refactored. 1: Aborting panics should more often have their schedule serialized, 2: Schedule is no longer part of the panic message, 3: There will now be multiple schedules serialized on multiple panics, 4: if `Config::immediately_return_on_panic` is set then we will return immediately on a failure and not finish unwinding the panic. (#202)
* Change scheduling points to always precede operations (#216)
* Change the backend for the tasks to be the Corosensei crate instead of the generators crate (#204)
* Add `SHUTTLE_PERSIST_SEED` in the RandomScheduler to persist schedule before running the test (to be used for aborting tests) (#201)
* Add `BatchSemaphore::close_no_scheduling_point` (#227)
* Add config for ungraceful shutdowns (#230)
* Add {RwLock, Mutex}::clear_poison (#233)
* Bump to rand 0.8.6 (#264)

# 0.8.1 (Jun 19, 2025)

* Fix bug in `BatchSemaphore` (#167)
* Fix bug in `RwLock` (#170)
* Add `current::reset_step_count` (#175)
* Add `spawn_local` (#176)
* Add `thread::scope` (#181)
* Add `AbortHandle` (#182)

# 0.8.0 (Sep 30, 2024)

* Add `BatchSemaphore` (#151)
* `block_on` now has one less thread switch point, which breaks schedules. (#155)
* `ReplayScheduler::set_target_clock` added (#156)
* Schedulers now receive references to `Task`s instead of `TaskId`s (#156)
* Expose `check_random_with_seed` (#161)
* Make `check_random` optionally take a seed by providing the environment variable `SHUTTLE_RANDOM_SEED` (#161)
* Shuttle Explorer extension (#163).
* `AnnotationScheduler` and annotated schedule support added under feature "annotation" (#163)

# 0.7.1 (May 31, 2024)

* Implement `try_send` and iterators for `mpsc` channels (#120)
* Implement `get_mut` for `Mutex` and `RwLock` (#120)

# 0.7.0 (March 7, 2024)

* Add support for task labels. These replace task tags, which are deprecated and will be removed in a future release. (#138)
* In the meantime, `Tag`s are now implemented with a trait. This is a breaking change from 0.6.1. (#111)
* Implement `is_finished()` for `future::JoinHandle` (#118)

# 0.6.1 (May 23, 2023)

* Add feature to tag tasks (#98)
* Add scheduler to check for uncontrolled nondeterminism (#96, #97)
* Support spurious wakeups for `thread::park` (#101)
* Support different leaders when `sync::Barrier` is reused (#102)
* Make `{Mutex, Condvar, RwLock}::new` const (#106)
* Improve tracing spans (#99)
* Fix spurious deadlocks with `FuturesUnordered` (#105)
* Split schedule output over multiple lines (#103)
* Bump `futures` dependency (#107)

# 0.6.0 (January 24, 2023)

This version renames the [`silence_atomic_ordering_warning` configuration option](https://docs.rs/shuttle/0.5.0/shuttle/struct.Config.html#structfield.silence_atomic_ordering_warning) to `silence_warnings`, as well as the corresponding environment variables, to enable future warnings to be controlled by the same mechanism.

* Implement `lazy_static` support (#93)

# 0.5.0 (November 22, 2022)

This version updates the embedded `rand` library to v0.8.
Tests that use `shuttle::rand` will need to [update to the v0.8 interface of `rand`](https://github.com/rust-random/rand/blob/master/CHANGELOG.md#080---2020-12-18),
which included some breaking changes.

* Update `rand` and other dependencies (#89)
* Implement abort for `future::JoinHandle` (#87)
* Correctly handle the main thread's thread-local storage destructors (#88)

# 0.4.1 (November 14, 2022)

* Make PCT scheduling not linear in max number of tasks (#84)

# 0.4.0 (September 30, 2022)

* Dependency updates

# 0.3.0 (August 29, 2022)

Note that clients using async primitives provided by Shuttle (task `spawn`, `block_on`, `yield_now`) will
need to be updated due to the renaming of the `asynch` module to `future` in this release.

* Rust 2021 conversion and dependency bumps (#76)
* Implement `thread::park` and `thread::unpark` (#77)
* Implement `std::hint` (#78)
* Rename the `asynch` module to `future` (#79)

# 0.2.0 (July 7, 2022)

Note that failing test schedules created by versions of Shuttle before 0.2.0 will not successfully
`replay` on version 0.2.0, and vice versa, as the changes below affect `Mutex` and `RwLock`
scheduling decisions.

* Implement `Mutex::try_lock` (#71)
* Implement `RwLock::{try_read, try_write}` (#72)
* Export a version of `std::sync::Weak` (#69)
* Provide better error messages for deadlocks caused by non-reentrant locking (#66)

# 0.1.0 (April 5, 2022)

* Implement `Condvar::wait_while` and `Condvar::wait_timeout_while` (#59)
* Remove implicit `Sized` bounds on `Mutex` and `RwLock` (#62)
* Dependency updates (#58, #60)

# 0.0.7 (September 21, 2021)

* Fix a number of issues in support for async tasks (#50, #51, #52, #54)
* Improve error messages when using Shuttle primitives outside a Shuttle test (#42)
* Add support for thread local storage (the `thread_local!` macro) (#43, #53)
* Add support for `Once` cells (#49)
* Simplify some dependencies to improve build times (#55)
* Move `context_switches` and `my_clock` functions into a new `current` module (#56)

# 0.0.6 (July 8, 2021)

* Add support for `std::sync::atomic` (#33)
* Add `shuttle::context_switches` to get a logical clock for an execution (#37)
* Track causality between threads (#38)
* Better handling for double panics and poisoned locks (#30, #40)
* Add option to not persist failures (#34)

# 0.0.5 (June 11, 2021)

* Fix a performance regression with `tracing` introduced by #24 (#31)
* Include default features for the `rand` crate to fix compilation issues (#29)

# 0.0.4 (June 1, 2021)

* Add a timeout option to run tests for a fixed amount of time (#25)
* Include task ID in all `tracing` log output (#24)
* Implement `thread::current` (#23)

# 0.0.3 (April 13, 2021)

* Update for Rust 1.51 (#11)
* Add option to bound how many steps a test runs on each iterations (#14)
* Remove option to configure the maximum number of threads/tasks (#16, #19)
* Make `yield_now` a hint to the scheduler to allow validating busy loops (#18)
* Add `ReplayScheduler::new_from_file` (#20)

# 0.0.2 (March 19, 2021)

* Add Default impl to RwLock (#7)
* Add option to persist schedules to a file (#4)

# 0.0.1 (March 2, 2021)

* Initial release
