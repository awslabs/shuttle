//! Shuttle's implementation of [`std::thread`].

use shuttle_engine::runtime::execution::ExecutionState;
use shuttle_engine::runtime::task::TaskId;
use shuttle_engine::runtime::thread;
use std::marker::PhantomData;
use std::num::NonZeroUsize;
use std::panic::Location;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

pub use std::thread::{panicking, Result};

/// A unique identifier for a running thread
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ThreadId {
    // TODO Should we add an execution id here, like Loom does?
    task_id: TaskId,
}

impl From<ThreadId> for usize {
    fn from(id: ThreadId) -> usize {
        id.task_id.into()
    }
}

/// A handle to a thread.
#[derive(Debug, Clone)]
pub struct Thread {
    name: Option<String>,
    id: ThreadId,
}

impl Thread {
    /// Gets the thread's name.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Gets the thread's unique identifier
    pub fn id(&self) -> ThreadId {
        self.id
    }

    /// Atomically makes the handle's token available if it is not already.
    pub fn unpark(&self) {
        thread::switch();

        ExecutionState::with(|s| {
            s.get_mut(self.id.task_id).unpark();
        });
    }
}

/// A scope to spawn scoped threads in.
///
/// See [`scope`] for details.
pub struct Scope<'scope, 'env: 'scope> {
    // The scope's threads hold this in an `Arc`, as std's do. A reference would put `'scope` into
    // the type of a scoped thread's result (see `RunningScopedThread`), which would make
    // `ScopedJoinHandle` invariant in `'scope`.
    data: std::sync::Arc<ScopeData>,
    scope: PhantomData<&'scope mut &'scope ()>,
    env: PhantomData<&'env mut &'env ()>,
}

/// The state that a scope shares with its threads.
#[derive(Debug)]
struct ScopeData {
    num_running_threads: AtomicUsize,
    main_task: TaskId,
    // Whether `main_task` is blocked at the end of `scope`, waiting for the scoped threads. Only then
    // may the last of them wake it. Before that, the task can be blocked on something else, such as
    // a `join` or an inner scope.
    main_task_waiting: AtomicBool,
    // The clocks of the scoped threads when each stopped running. `main_task` takes them at the end
    // of `scope`, because the end of a scope happens after its threads end, as a join of each would.
    clock: std::sync::Mutex<shuttle_engine::runtime::task::clock::VectorClock>,
}

impl std::fmt::Debug for Scope<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scope")
            .field(
                "num_running_threads",
                &self.data.num_running_threads.load(Ordering::Relaxed),
            )
            .field("main_thread", &self.data.main_task)
            .finish_non_exhaustive()
    }
}

impl<'scope> Scope<'scope, '_> {
    /// Spawns a new thread within a scope, returning a [`ScopedJoinHandle`] for it.
    ///
    /// Unlike non-scoped threads, threads spawned with this function may
    /// borrow non-`'static` data from the outside the scope. See [`scope`] for
    /// details.
    #[track_caller]
    pub fn spawn<F, T>(&'scope self, f: F) -> ScopedJoinHandle<'scope, T>
    where
        F: FnOnce() -> T + Send + 'scope,
        T: Send + 'scope,
    {
        self.spawn_named(f, None, None, Location::caller())
    }

    /// [`Scope::spawn`], with the name and stack size a [`Builder`] was given. `caller` is the
    /// caller of the public method, which `#[track_caller]` cannot reach from here.
    fn spawn_named<F, T>(
        &'scope self,
        f: F,
        name: Option<String>,
        stack_size: Option<usize>,
        caller: &'static Location<'static>,
    ) -> ScopedJoinHandle<'scope, T>
    where
        F: FnOnce() -> T + Send + 'scope,
        T: Send + 'scope,
    {
        // A task that a destructor spawns while the execution is torn down never runs (see
        // `ExecutionState::tear_down`), so the scope would wait for it forever. And if that wait is
        // stopped, the thread would outlive the scope that it borrows from.
        assert!(
            !ExecutionState::with(|s| s.in_cleanup()),
            "a destructor spawned a scoped thread while the execution was being torn down, but tasks don't run \
             once an execution is over"
        );
        self.data.num_running_threads.fetch_add(1, Ordering::Relaxed);

        let finished = std::sync::Arc::new(AtomicBool::new(false));
        let scope_closure = {
            let finished = finished.clone();
            let data = std::sync::Arc::clone(&self.data);
            move || {
                let ret = f();

                if ExecutionState::with(|s| s.exit_current_truncates_execution()) {
                    thread::switch();
                }

                finished.store(true, Ordering::Relaxed);

                // The thread counts as running until the guard is dropped, which is after `ret`.
                let thread_clock = ExecutionState::with(|s| s.increment_clock().clone());
                let running = RunningScopedThread {
                    scope: data,
                    thread_clock,
                };
                (ret, running)
            }
        };

        // Note: Scoped threads wrap their inner function in some additional logic (above) to update the `finished` variable on termination.
        // This logic is expected to run atomically with scoped thread termination, so there *cannot* be a switch after the atomic store.
        // To avoid violating this invariant, we pass `switch_before_exit = false` (below). Instead, we provide our own context switch on exit
        // (above) in the `scope_closure` *before* setting `finished` to be `true`.

        // SAFETY:
        // In order for the call to be safe, we need to ensure:
        // * What `scope_closure` and its result borrow stays valid while the thread can use it.
        //
        // `scope_closure` captures only `f` and two `Arc`s, and `F` and `T` are `'scope`. So what
        // `scope_closure` and its result borrow is valid at least until `scope` returns or unwinds.
        // `spawn_named` counts the thread in `num_running_threads` before it spawns it. Only the drop
        // of its `RunningScopedThread` takes it off the count, after the result of `f` is dropped or
        // moved out by `join`. If the count isn't 0 when `scope` would return or resume a panic, it
        // blocks with `block(false)` until the drop that takes the count to 0 unblocks it.
        //
        // If the execution ends before the count is 0, as when `f` panics, teardown frees nothing
        // that the thread can still use (see `ExecutionState::tear_down`).
        let handle = unsafe { spawn_named_unchecked(scope_closure, name, stack_size, false, caller) };

        ScopedJoinHandle {
            handle,
            finished,
            _marker: PhantomData,
        }
    }
}

/// Counts a scoped thread as running until it is dropped. The thread returns it with its result,
/// and it goes after the result, so the scope can't end while the result's destructor still runs.
/// The result can borrow from the scope's environment, which is also why std counts a scoped thread
/// as running until its result is gone.
///
/// It is dropped after the result: by the thread when its handle is gone, by `join` once it has
/// taken the result out, or with the handle.
#[derive(Debug)]
struct RunningScopedThread {
    scope: std::sync::Arc<ScopeData>,
    // The thread's clock when its function returned. Another task can drop the guard, such as the
    // owner when it drops the handle, so the guard passes on this clock as well as the dropper's.
    thread_clock: shuttle_engine::runtime::task::clock::VectorClock,
}

impl Drop for RunningScopedThread {
    fn drop(&mut self) {
        ExecutionState::with(|s| {
            let mut clock = self.scope.clock.lock().unwrap();
            clock.update(&self.thread_clock);
            clock.update(s.increment_clock());
        });

        if self.scope.num_running_threads.fetch_sub(1, Ordering::Relaxed) == 1
            && self.scope.main_task_waiting.load(Ordering::Relaxed)
        {
            ExecutionState::with(|s| s.get_mut(self.scope.main_task).unblock());
        }
    }
}

/// Creates a scope for spawning scoped threads.
///
/// The function passed to `scope` will be provided a [`Scope`] object,
/// through which scoped threads can be [spawned][`Scope::spawn`].
pub fn scope<'env, F, T>(f: F) -> T
where
    F: for<'scope> FnOnce(&'scope Scope<'scope, 'env>) -> T,
{
    let scope = Scope {
        data: std::sync::Arc::new(ScopeData {
            num_running_threads: AtomicUsize::new(0),
            main_task: ExecutionState::with(|s| s.current().id()),
            main_task_waiting: AtomicBool::new(false),
            clock: std::sync::Mutex::new(shuttle_engine::runtime::task::clock::VectorClock::new()),
        }),
        env: PhantomData,
        scope: PhantomData,
    };

    // If `f` panics, the scope still waits for its threads before the panic goes on, as in std. The
    // threads can borrow what the panic drops as it unwinds.
    let ret = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&scope)));

    if scope.data.num_running_threads.load(Ordering::Relaxed) != 0 {
        tracing::info!("thread blocked, waiting for completion of scoped threads");
        scope.data.main_task_waiting.store(true, Ordering::Relaxed);
        ExecutionState::with(|s| s.current_mut().block(false));
        thread::switch();
    }

    ExecutionState::with(|s| s.update_clock(&scope.data.clock.lock().unwrap()));

    match ret {
        Ok(ret) => ret,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

/// Spawn a new thread, returning a JoinHandle for it.
///
/// The join handle can be used (via the `join` method) to block until the child thread has
/// finished.
#[track_caller]
pub fn spawn<F, T>(f: F) -> JoinHandle<T>
where
    F: FnOnce() -> T,
    F: Send + 'static,
    T: Send + 'static,
{
    spawn_named(f, None, None, Location::caller())
}

fn spawn_named<F, T>(
    f: F,
    name: Option<String>,
    stack_size: Option<usize>,
    caller: &'static Location<'static>,
) -> JoinHandle<T>
where
    F: FnOnce() -> T,
    F: Send + 'static,
    T: Send + 'static,
{
    // SAFETY: F is static so all captured references must be `static and therefore
    // will outlive the spawned continuation
    unsafe { spawn_named_unchecked(f, name, stack_size, true, caller) }
}

/// Must ensure all captured references in f are valid for at least as long as the spawned continuation will run
unsafe fn spawn_named_unchecked<F, T>(
    f: F,
    name: Option<String>,
    stack_size: Option<usize>,
    switch_before_exit: bool,
    caller: &'static Location<'static>,
) -> JoinHandle<T>
where
    F: FnOnce() -> T,
    T: Send,
{
    // TODO Check if it's worth avoiding the call to `ExecutionState::config()` if we're going
    // TODO to use an existing continuation from the pool.
    let stack_size = stack_size.unwrap_or_else(|| ExecutionState::with(|s| s.config.stack_size));
    let result = std::sync::Arc::new(std::sync::Mutex::new(None));
    let task_id = {
        let result = std::sync::Arc::clone(&result);

        // Allocate `thread_fn` on the heap and assume a `'static` bound.
        let f: Box<dyn FnOnce()> = Box::new(move || thread_fn(f, switch_before_exit, result));
        let f: Box<dyn FnOnce() + 'static> = unsafe { std::mem::transmute(f) };

        ExecutionState::spawn_thread(f, stack_size, name.clone(), None, caller)
    };

    let thread = Thread {
        id: ThreadId { task_id },
        name,
    };

    JoinHandle {
        task_id,
        thread,
        result,
    }
}

/// Body of a Shuttle thread, that runs the given closure, handles thread-local destructors, and
pub(crate) use shuttle_engine::thread_support::thread_fn;

/// An owned permission to join on a scoped thread (block on its termination).
///
/// See [`Scope::spawn`] for details.
#[derive(Debug)]
pub struct ScopedJoinHandle<'scope, T> {
    handle: JoinHandle<(T, RunningScopedThread)>,
    finished: std::sync::Arc<AtomicBool>,
    _marker: PhantomData<&'scope T>,
}

impl<T> ScopedJoinHandle<'_, T> {
    /// Waits for the associated thread to finish.
    pub fn join(self) -> Result<T> {
        // The thread stops counting as running here, once its result is out of the handle.
        self.handle.join().map(|(value, _running)| value)
    }

    /// Extracts a handle to the underlying thread.
    pub fn thread(&self) -> &Thread {
        self.handle.thread()
    }

    /// Checks if the associated thread has finished running its main function.
    ///
    /// This might return `true` for a brief moment after the thread's main
    /// function has returned, but before the thread itself has stopped running.
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Relaxed)
    }
}

/// An owned permission to join on a thread (block on its termination).
#[derive(Debug)]
pub struct JoinHandle<T> {
    task_id: TaskId,
    thread: Thread,
    result: std::sync::Arc<std::sync::Mutex<Option<Result<T>>>>,
}

unsafe impl<T> Send for JoinHandle<T> {}
unsafe impl<T> Sync for JoinHandle<T> {}

impl<T> JoinHandle<T> {
    /// Waits for the associated thread to finish.
    pub fn join(self) -> Result<T> {
        let is_finished = ExecutionState::with(|state| state.get(self.task_id).finished());
        // If the joinee task is finished then the joiner will not block
        if is_finished {
            thread::switch();
        }

        let should_block = ExecutionState::with(|state| {
            let me = state.current().id();
            let target = state.get_mut(self.task_id);
            if target.set_waiter(me) {
                state.current_mut().block(false);
                true
            } else {
                false
            }
        });

        if should_block {
            thread::switch();
        }

        // Waiting thread inherits the clock of the finished thread
        ExecutionState::with(|state| {
            let target = state.get_mut(self.task_id);
            let clock = target.clock.clone();
            state.update_clock(&clock);
        });

        // A thread that execution teardown dropped (see `ExecutionState::tear_down`) has no result,
        // much as one that panicked has none.
        self.result.lock().unwrap().take().unwrap_or_else(|| {
            Err(Box::new(
                "the thread was dropped at the end of the execution, without running",
            ))
        })
    }

    /// Extracts a handle to the underlying thread.
    pub fn thread(&self) -> &Thread {
        &self.thread
    }

    /// Checks if the associated thread has finished running its main function.
    ///
    /// A thread is finished here once its task has ended, which is after its thread-local values
    /// have been dropped and its result has been stored, so a `true` means a `join` will not block.
    ///
    /// Unlike [`join`](JoinHandle::join), this takes no scheduling point: it only reads the other
    /// task's state, which that task cannot observe, exactly as std's atomic load of a flag cannot.
    /// A loop that waits for the thread to finish therefore has to give the scheduler a chance to
    /// run it, with [`yield_now`], as a spin loop under Shuttle always does.
    ///
    /// ## Panics
    /// Panics if called outside a Shuttle execution.
    pub fn is_finished(&self) -> bool {
        ExecutionState::with(|state| state.get(self.task_id).finished())
    }
}

/// Cooperatively gives up a timeslice to the Shuttle scheduler.
///
/// Some Shuttle schedulers use this as a hint to deprioritize the current thread in order for other
/// threads to make progress (e.g., in a spin loop).
///
/// Like [`std::thread::yield_now`], this doesn't wake the current task. So a future that calls it
/// in its poll gets polled again only when something wakes the future.
pub fn yield_now() {
    shuttle_engine::thread_support::yield_now();
}

/// Puts the current thread to sleep for at least the specified amount of time.
// Note that Shuttle does not model time, so this behaves just like a context switch.
pub fn sleep(_dur: Duration) {
    thread::switch();
}

/// Puts the current thread to sleep for at least the specified number of milliseconds.
///
/// Mirrors std's long-deprecated `sleep_ms`, so that code that still calls it builds under Shuttle.
#[deprecated(since = "0.1.6", note = "replaced by `sleep`")]
pub fn sleep_ms(ms: u32) {
    sleep(Duration::from_millis(u64::from(ms)))
}

/// Returns the parallelism [`Config::available_parallelism`] configures, which is 4 by default.
///
/// std returns an estimate of the parallelism the host offers. Shuttle runs every task of an
/// execution on one OS thread, so that number says nothing about the test, and reading it makes the
/// test depend on the machine it runs on: a thread pool or a sharded structure sized by it has a
/// different shape on every host, and a schedule that fails on one does not replay on another.
/// Shuttle therefore answers with the configured value, which is the same on every host and in
/// every execution of the test, and never returns an error.
///
/// A test that wants a different number sets `available_parallelism` in its [`Config`]. A replay
/// uses the value of the `Config` it is given, as it does for `stack_size`, so a replay of such a
/// test has to set it too.
///
/// [`Config`]: shuttle_engine::Config
/// [`Config::available_parallelism`]: shuttle_engine::Config::available_parallelism
///
/// ## Panics
/// Panics if called outside a Shuttle execution.
pub fn available_parallelism() -> std::io::Result<NonZeroUsize> {
    Ok(ExecutionState::with(|state| state.config.available_parallelism))
}

/// Get a handle to the thread that invokes it
pub fn current() -> Thread {
    let (task_id, name) = ExecutionState::with(|s| {
        let me = s.current();
        (me.id(), me.name())
    });

    Thread {
        id: ThreadId { task_id },
        name,
    }
}

/// Blocks unless or until the current thread's token is made available (may wake spuriously).
pub fn park() {
    let switch = ExecutionState::with(|s| s.current_mut().park());

    // We only need to context switch if the park token was unavailable. If it was available, then
    // any execution reachable by context switching here would also be reachable by having not
    // chosen this thread at the last context switch, because the park state of a thread is only
    // observable by the thread itself. We also mark it as an explicit yield request by the task,
    // since otherwise some schedulers might prefer to to reschedule the current task, which in this
    // context would result in spurious wakeups triggering nearly every time.
    if switch {
        ExecutionState::request_yield();
        thread::switch();
    }
}

/// Blocks unless or until the current thread's token is made available or the specified duration
/// has been reached (may wake spuriously).
///
/// Note that Shuttle does not model time, so this behaves identically to `park`. In particular,
/// Shuttle does not assume that the timeout will ever fire, so if all threads are blocked in a call
/// to `park_timeout` it will be treated as a deadlock.
pub fn park_timeout(_dur: Duration) {
    park();
}

/// Blocks unless or until the current thread's token is made available or the specified number of
/// milliseconds has passed (may wake spuriously).
///
/// Mirrors std's long-deprecated `park_timeout_ms`, so that code that still calls it builds under
/// Shuttle. As Shuttle does not model time, this behaves identically to [`park`].
#[deprecated(since = "0.1.6", note = "replaced by `park_timeout`")]
pub fn park_timeout_ms(_ms: u32) {
    park();
}

/// Thread factory, which can be used in order to configure the properties of a new thread.
#[derive(Debug, Default)]
pub struct Builder {
    name: Option<String>,
    stack_size: Option<usize>,
}

impl Builder {
    /// Generates the base configuration for spawning a thread, from which configuration methods can be chained.
    pub fn new() -> Self {
        Self {
            name: None,
            stack_size: None,
        }
    }

    /// Names the thread-to-be. Currently the name is used for identification only in panic messages.
    pub fn name(mut self, name: String) -> Self {
        self.name = Some(name);
        self
    }

    /// Sets the size of the stack (in bytes) for the new thread.
    pub fn stack_size(mut self, stack_size: usize) -> Self {
        self.stack_size = Some(stack_size);
        self
    }

    /// Spawns a new thread by taking ownership of the Builder, and returns an `io::Result` to its `JoinHandle`.
    #[track_caller]
    pub fn spawn<F, T>(self, f: F) -> std::io::Result<JoinHandle<T>>
    where
        F: FnOnce() -> T,
        F: Send + 'static,
        T: Send + 'static,
    {
        Ok(spawn_named(f, self.name, self.stack_size, Location::caller()))
    }

    /// Spawns a new scoped thread by taking ownership of the Builder, and returns an `io::Result` to
    /// its [`ScopedJoinHandle`].
    ///
    /// Like [`Scope::spawn`], but with the name and stack size this Builder was given. Spawning
    /// never fails under Shuttle, so the result is always `Ok`.
    #[track_caller]
    pub fn spawn_scoped<'scope, 'env, F, T>(
        self,
        scope: &'scope Scope<'scope, 'env>,
        f: F,
    ) -> std::io::Result<ScopedJoinHandle<'scope, T>>
    where
        F: FnOnce() -> T + Send + 'scope,
        T: Send + 'scope,
    {
        Ok(scope.spawn_named(f, self.name, self.stack_size, Location::caller()))
    }

    /// Spawns a new thread without the `'static` bound on `f` and its return value, by taking
    /// ownership of the Builder.
    ///
    /// Mirrors std's unstable `spawn_unchecked`. Spawning never fails under Shuttle, so the result
    /// is always `Ok`.
    ///
    /// # Safety
    ///
    /// The caller has to ensure that everything `f` borrows, and everything the value it returns
    /// borrows, outlives the spawned thread. Shuttle cannot stop the thread when the borrow ends:
    /// if nothing joins the handle, the thread runs until the execution ends, and so do the
    /// destructors of its locals. [`Scope::spawn`] is the safe way to lend a thread a borrow.
    #[track_caller]
    pub unsafe fn spawn_unchecked<'a, F, T>(self, f: F) -> std::io::Result<JoinHandle<T>>
    where
        F: FnOnce() -> T + Send + 'a,
        T: Send + 'a,
    {
        // SAFETY: the caller promises that everything `f` and `T` borrow outlives the thread.
        Ok(unsafe { spawn_named_unchecked(f, self.name, self.stack_size, true, Location::caller()) })
    }
}

pub use shuttle_engine::thread_support::{AccessError, LocalKey};
