use crate::backtrace_enabled;
use crate::current::get_name_for_task;
use crate::runtime::execution::{ExecutionState, TASK_ID_TO_TAGS};
use crate::runtime::storage::{AlreadyDestructedError, StorageKey, StorageMap};
use crate::runtime::task::clock::VectorClock;
use crate::runtime::task::labels::Labels;
use crate::runtime::thread;
use crate::runtime::thread::continuation::{
    ContinuationInput, ContinuationOutput, ContinuationPool, PooledContinuation,
};
use crate::sync_types::{ResourceSignature, ResourceType};
use crate::thread_support::LocalKey;
use bitvec::prelude::*;
use corosensei::Yielder;
use std::any::Any;
use std::backtrace::Backtrace;
use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Debug;
use std::future::Future;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::panic::Location;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;
use tracing::{error_span, event, field, Level, Span};

pub mod clock;
pub mod labels;
pub mod waker;
use waker::{make_nested_waker, make_waker};

// A note on terminology: we have competing notions of threads floating around. Here's the
// convention for disambiguating them:
// * A "thread" is a user-level unit of concurrency. User code creates threads, passes data
//   between them, etc.
// * A "future" is another user-level unit of concurrency, corresponding directly to Rust's notion
//   in std::future::Future. A future has a single method `poll` that can be used to resume
//   executing its computation. Both futures and threads are implemented in Task,
//   which wraps a continuation that is resumed when the task is scheduled.
// * A "task" is the Shuttle executor's reflection of a user-level unit of concurrency. Each task
//   has a corresponding continuation, which is the user-level code it runs, as well as a state like
//   "blocked", "runnable", etc. Scheduling algorithms take as input the state of all tasks
//   and decide which task should execute next. A context switch is when one task stops executing
//   and another begins.
// * A "continuation" is a low-level implementation of green threading for concurrency. Each
//   Task contains a corresponding continuation. When the Shuttle executor context switches to a
//   Task, the executor resumes that task's continuation until it yields, which happens when its
//   thread decides it might want to context switch (e.g., because it's blocked on a lock).

pub const DEFAULT_INLINE_TASKS: usize = 16;

/// A reserved label that is used to assign readable names to tasks for debugging.
///
/// To make debugging easier, if a task is assigned a `TaskName(s)` Label,
/// Shuttle will display the String `s` in addition to the `TaskId` in debug output.
#[derive(Clone, PartialEq, Eq)]
pub struct TaskName(String);

impl From<String> for TaskName {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for TaskName {
    fn from(s: &str) -> Self {
        Self(String::from(s))
    }
}

impl std::fmt::Debug for TaskName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<TaskName> for String {
    fn from(task_name: TaskName) -> Self {
        task_name.0
    }
}

impl<'a> From<&'a TaskName> for &'a String {
    fn from(task_name: &'a TaskName) -> Self {
        &task_name.0
    }
}

/// A special label that can be used to set labels for a task when it is spawned.
///
/// By default, when a task or thread T is spawned, it inherits all labels from its parent.
/// It's often useful to modify or add new Labels to T.  One approach is to put label changes
/// at the beginning of the closure that is passed to `spawn`, but this approach has the drawback
/// that the changes are applied only when T is first selected for execution, and the closure
/// is invoked.  To overcome this drawback, we introduce the `ChildLabelFn` label.  If a parent
/// task or thread has a `ChildLabelFn` set when it spawns a new child task or thread, the
/// child's label set at spawn time will be modified by applying the function inside the `ChildLabelFn`.
///
/// # Example
/// The following example shows how a `ChildLabelFn` can be used to set up names for the next child(ren)
/// that will be spawned by a parent task (see `shuttle/tests/basic/labels.rs` for runnable versions).
/// ```ignore
/// # use shuttle_engine::current::{me, set_label_for_task, get_name_for_task, ChildLabelFn, TaskName};
/// # use std::sync::Arc;
/// // In the parent, set up a `ChildLabelFn` that assigns a name to the child task
/// shuttle::check_dfs(|| {
///   set_label_for_task(me(), ChildLabelFn(Arc::new(|_task_id, labels| { labels.insert(TaskName::from("ChildTask")); })));
///   shuttle::thread::spawn(|| {
///     assert_eq!(get_name_for_task(me()).unwrap(), TaskName::from("ChildTask")); // child task already has the name
///     // ... rest of child
///   }).join().unwrap();
/// }, None);
/// ```
#[derive(Clone)]
#[allow(clippy::type_complexity)]
pub struct ChildLabelFn(pub Arc<dyn Fn(TaskId, &mut Labels) + 'static>);

impl Debug for ChildLabelFn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ChildLabelFn")
    }
}

/// A `Tag` is an optional piece of metadata associated with a task (a thread or spawned future) to
/// aid debugging.
///
/// It is automatically implemented for types which implement `Taggable` and are `Any`.
///
/// When set, the tag will be included in the [Debug] representation of [TaskId]s, which can help
/// identify tasks in failing Shuttle tests. A task's [Tag] can be set with the
/// [set_tag_for_current_task](crate::current::set_tag_for_current_task) function. Newly spawned
/// threads and futures inherit the tag of their parent at spawn time.
#[deprecated]
#[allow(deprecated)]
pub trait Tag: Taggable {
    /// Return the tag as `Any`, typically so that it can be downcast to a known concrete type
    fn as_any(&self) -> &dyn Any;
}
/// `Taggable` is a marker trait which types implementing `Tag` have to implement.
/// It exists since we both want to provide a blanket implementation of `as_any`, and have users
/// opt in to a type being able to be used as a tag. If we did not have this trait, then `Tag`
/// would be automatically implemented for most types (as most types are `Debug + Any`), which
/// opens up for accidentally using a type which was not intended to be used as a tag as a tag.
#[deprecated]
pub trait Taggable: Debug {}

#[allow(deprecated)]
impl<T> Tag for T
where
    T: Taggable + Any,
{
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A task signature is an identifier that is intended to be *mostly* stable across executions
/// and allow for categorization of tasks according to how they were created. It provides two
/// levels of granularity: static (compile-time) spawn location and dynamic (run-time) context where
/// that spawn location was reached. The static spawn location and signature are each represented
/// by a u64 so that the details of how they are computed can be non-breaking changes in the future.
/// Hashes are all pre-computed for fast checking of equality of signatures at runtime.
#[derive(Debug, Clone)]
pub struct TaskSignature {
    /// The task creation stack is a tuple of (create location, number of tasks created at that location in the parent)
    task_creation_stack: Vec<(&'static Location<'static>, u32)>,
    spawn_call_site_hash: u64,
    parent_signature_hash: u64,
    signature_hash: u64,
    child_counters: HashMap<&'static Location<'static>, u32>,
}

impl TaskSignature {
    pub fn new_parentless(spawn_call_site: &'static Location<'static>) -> TaskSignature {
        let mut hasher = DefaultHasher::new();
        let task_creation_stack = vec![(spawn_call_site, 0)];
        task_creation_stack.hash(&mut hasher);
        let signature_hash = hasher.finish();
        spawn_call_site.hash(&mut hasher);

        Self {
            task_creation_stack,
            spawn_call_site_hash: hasher.finish(),
            parent_signature_hash: 0,
            signature_hash,
            child_counters: HashMap::new(),
        }
    }

    pub fn new_child(&mut self, spawn_call_site: &'static Location<'static>) -> Self {
        let mut hasher = DefaultHasher::new();
        let counter = self
            .child_counters
            .entry(spawn_call_site)
            .and_modify(|c| *c += 1)
            .or_insert(1);
        let mut task_creation_stack = self.task_creation_stack.clone();
        task_creation_stack.push((spawn_call_site, *counter));

        spawn_call_site.hash(&mut hasher);
        let spawn_call_site_hash = hasher.finish();

        task_creation_stack.hash(&mut hasher);

        Self {
            task_creation_stack,
            parent_signature_hash: self.signature_hash,
            spawn_call_site_hash,
            signature_hash: hasher.finish(),
            child_counters: HashMap::new(),
        }
    }

    #[track_caller]
    pub fn new_resource(&mut self, resource_type: ResourceType) -> ResourceSignature {
        let static_create_location = Location::caller();
        let counter = self
            .child_counters
            .entry(static_create_location)
            .and_modify(|c| *c += 1)
            .or_insert(1);

        ResourceSignature::new(resource_type, static_create_location, self.signature_hash, *counter)
    }

    /// Hash of the static location within the source code where the task was spawned
    pub fn static_create_location_hash(&self) -> u64 {
        self.spawn_call_site_hash
    }

    /// Combined signature of the static location and dynamic context
    /// context where the task was spawned.
    pub fn signature_hash(&self) -> u64 {
        self.signature_hash
    }

    /// Signature hash of the parent of this task
    pub fn parent_signature_hash(&self) -> u64 {
        self.parent_signature_hash
    }
}

impl Hash for TaskSignature {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.task_creation_stack.hash(state);
    }
}

impl PartialEq for TaskSignature {
    fn eq(&self, other: &Self) -> bool {
        self.signature_hash == other.signature_hash
    }
}

impl Eq for TaskSignature {}

/// A task's default `tracing` dispatcher, parked while the task is switched out (see
/// `Execution::park_task_default`).
#[derive(Debug)]
pub(crate) struct ParkedDefault(Option<tracing::dispatcher::DefaultGuard>);

impl ParkedDefault {
    pub(crate) fn new(guard: tracing::dispatcher::DefaultGuard) -> Self {
        Self(Some(guard))
    }

    /// Reinstates the task's default dispatcher.
    pub(crate) fn reinstate(mut self) {
        drop(self.0.take());
    }
}

impl Drop for ParkedDefault {
    // Only reached when the task's stack is leaked (see `ExecutionState::tear_down`), or the task is
    // dropped some other way while switched out. Reinstating the task's default lets the guards on
    // its stack restore their priors in order as the stack unwinds, which leaves the execution's
    // default in place. A stack that is leaked instead of unwound would leave the task's default
    // installed for good, so in that case keep the execution's default, and leak the guard along
    // with the stack.
    fn drop(&mut self) {
        if let Some(guard) = self.0.take() {
            if std::thread::panicking() || ExecutionState::execution_stopped() {
                std::mem::forget(guard);
            }
        }
    }
}

/// The slot in which a future task keeps its future, a `RefCell<Option<F>>` in an allocation of its
/// own (see `Task::from_future`). The loop that polls the future borrows the slot for exactly as
/// long as it polls the future. So a future task whose slot is not borrowed, and which has not
/// finished, is parked between two polls, and execution teardown can cancel it there, without
/// unwinding its stack (see `ExecutionState::tear_down`).
trait FutureSlot {
    /// Whether the future is being polled.
    fn is_being_polled(&self) -> bool;
}

impl<F> FutureSlot for RefCell<Option<F>> {
    fn is_being_polled(&self) -> bool {
        self.try_borrow_mut().is_err()
    }
}

/// Poll the future in `slot` where it is.
fn poll_in_place<F: Future>(slot: &RefCell<Option<F>>, cx: &mut Context<'_>) -> Poll<F::Output> {
    let mut slot = slot.borrow_mut();
    let future = slot
        .as_mut()
        .expect("a future task drops its future only when it stops polling it");
    // SAFETY: nothing moves the future out of the slot, whose allocation stays where it is, so the
    // future stays where it is until it is dropped there.
    unsafe { Pin::new_unchecked(future) }.poll(cx)
}

/// A `Task` represents a user-level unit of concurrency. Each task has an `id` that is unique within
/// the execution, and a `state` reflecting whether the task is runnable (enabled) or not.
#[derive(Debug)]
pub struct Task {
    pub(super) id: TaskId,
    pub(super) parent_task_id: Option<TaskId>,
    pub(super) state: TaskState,
    pub(super) detached: bool,
    park_state: ParkState,

    // The task's default `tracing` dispatcher while the task is switched out. Declared before
    // `continuation`, so that it is dropped before the task's stack is (see `ParkedDefault`).
    pub(super) parked_default: Option<ParkedDefault>,

    // The slot of a future task's future (see `FutureSlot`), until the task finishes. `None` for
    // threads.
    future: Option<Weak<dyn FutureSlot>>,

    // `None` only once execution teardown has taken it, and then `yielder` is null once the stack is
    // gone.
    pub(super) continuation: Option<Rc<RefCell<PooledContinuation>>>,
    pub(super) yielder: *const Yielder<ContinuationInput, ContinuationOutput>,

    pub clock: VectorClock,

    waiter: Option<TaskId>,

    // While the task is blocked in a timed wait, the wait's deadline (see `block_with_timeout`).
    timeout: Option<Duration>,

    // Whether the task's last timed wait timed out (see `take_timed_out`).
    timed_out: bool,

    // Remember whether the waker was invoked while we were running
    woken: bool,

    // Whether the task's outermost poll loop is polling its future (see `PollLoop`).
    polling: bool,

    // The `block_on`s that run inside a poll of this task, innermost last, with their wakes (see
    // `enter_block_on`).
    nested_polls: Vec<NestedPoll>,

    // The id that the next `block_on` inside a poll of this task gets.
    next_nested_poll: NestedPollId,

    name: Option<String>,

    local_storage: StorageMap,

    // The `Span` which looks like this: step{task=task_id}, or, if step count recording is enabled, like this:
    // step{task=task_id i=step_count}. Becomes the parent of the spans created by the `Task`.
    pub step_span: Span,

    // The current `Span` "stack" of the `Task`.
    // `Span`s are stored such that the `Task`s current `Span` is at `span_stack[0]`, that `Span`s parent (if it exists)
    // is at `span_stack[1]`, and so on, until `span_stack[span_stack.len()-1]`, which is the "outermost" (left-most when printed)
    // `Span`. This means that `span_stack[span_stack.len()-1]` will usually be the `Span` saying `execution{i=X}`.
    // We `pop` it empty when resuming a `Task`, and `push` + `exit` `tracing::Span::current()`
    // until there is no entered `Span` when we switch out of the `Task`.
    // There are two things to note:
    // 1: We have to own the `Span`s (versus storing `Id`s) for the `Span` to not get dropped while the task is switched out.
    // 2: We have to store the stack of `Span`s in order to return to the correct `Span` once the `Entered<'_>` from an
    //    `instrument`ed future is dropped.
    pub(super) span_stack: Vec<Span>,

    // Arbitrarily settable tag which is inherited from the parent.
    #[allow(deprecated)]
    tag: Option<Arc<dyn Tag>>,

    /// If [`crate::CAPTURE_BACKTRACE`] is set then this will be populated on task block.
    /// If the test then fails, then each task's backtrace will be printed.
    pub backtrace: Option<Backtrace>,

    /// The signature of a Task; this is an identifier that is *not* guaranteed to be unique but should be *mostly*
    /// stable across iterations in a single Shuttle test. Tasks with the same signature are very likely to exhibit
    /// similar behavior
    pub signature: TaskSignature,
}

#[allow(deprecated)]
impl Task {
    /// Create a task from a continuation
    #[allow(clippy::too_many_arguments)]
    fn new(
        f: Box<dyn FnOnce() + 'static>,
        stack_size: usize,
        id: TaskId,
        name: Option<String>,
        clock: VectorClock,
        parent_span_id: Option<tracing::span::Id>,
        schedule_len: usize,
        tag: Option<Arc<dyn Tag>>,
        parent_task_id: Option<TaskId>,
        signature: TaskSignature,
    ) -> Self {
        #[cfg(all(any(test, feature = "vector-clocks"), not(feature = "bench-no-vector-clocks")))]
        assert!(id.0 < clock.time.len());
        let mut continuation = ContinuationPool::acquire(stack_size);
        continuation.initialize(f);
        let yielder = continuation.yielder;
        let continuation = Rc::new(RefCell::new(continuation));

        let step_span =
            error_span!(parent: parent_span_id.clone(), "step", task = format!("{:?}", id), i = field::Empty);
        // Note that this is slightly lazy — we are starting storing at the step_span, but could have gotten the
        // full `Span` stack and stored that. It should be fine, but if any issues arise, then full storing should
        // be tried.
        let span_stack = vec![step_span.clone()];

        let mut task = Self {
            id,
            parent_task_id,
            state: TaskState::Runnable,
            parked_default: None,
            future: None,
            continuation: Some(continuation),
            yielder,
            clock,
            waiter: None,
            timeout: None,
            timed_out: false,
            woken: false,
            polling: false,
            nested_polls: Vec::new(),
            next_nested_poll: NestedPollId(0),
            detached: false,
            park_state: ParkState::default(),
            name,
            step_span,
            span_stack,
            local_storage: StorageMap::new(),
            tag: None,
            backtrace: None,
            signature,
        };

        if let Some(tag) = tag {
            task.set_tag(tag);
        }

        // Note: the tests for the task signature in [`crate::tests::basic::task`] depend on tracing the task signature and creation point here
        error_span!(parent: parent_span_id, "new_task", parent = ?parent_task_id, i = schedule_len).in_scope(
            || event!(Level::DEBUG, task_id = ?task.id, signature = task.signature.signature_hash(), static_create_location = task.signature.static_create_location_hash(), "created task"),
        );

        task
    }

    #[allow(clippy::too_many_arguments)]
    pub fn from_closure(
        f: Box<dyn FnOnce() + 'static>,
        stack_size: usize,
        id: TaskId,
        name: Option<String>,
        clock: VectorClock,
        parent_span_id: Option<tracing::span::Id>,
        schedule_len: usize,
        tag: Option<Arc<dyn Tag>>,
        parent_task_id: Option<TaskId>,
        signature: TaskSignature,
    ) -> Self {
        Self::new(
            f,
            stack_size,
            id,
            name,
            clock,
            parent_span_id,
            schedule_len,
            tag,
            parent_task_id,
            signature,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn from_future<F>(
        future: F,
        stack_size: usize,
        id: TaskId,
        name: Option<String>,
        clock: VectorClock,
        parent_span_id: Option<tracing::span::Id>,
        schedule_len: usize,
        tag: Option<Arc<dyn Tag>>,
        parent_task_id: Option<TaskId>,
        signature: TaskSignature,
    ) -> Self
    where
        F: Future<Output = ()> + 'static,
    {
        // The future lives in the slot, where it stays pinned (see `poll_in_place`). The loop below
        // owns the slot, and the task keeps a weak reference to it (see `FutureSlot`).
        let slot = Rc::new(RefCell::new(Some(future)));
        let weak_slot: Weak<dyn FutureSlot> = Rc::downgrade(&slot) as _;

        let mut task = Self::new(
            Box::new(move || {
                let waker = ExecutionState::with(|state| state.current_mut().waker());
                let cx = &mut Context::from_waker(&waker);
                loop {
                    ExecutionState::with(|state| state.current_mut().start_poll_in(PollLoop::Outermost));
                    let ready = poll_in_place(&slot, cx).is_ready();
                    ExecutionState::with(|state| state.current_mut().end_poll_in(PollLoop::Outermost, !ready));
                    if ready {
                        break;
                    }
                    if thread::switch_between_polls() {
                        // Execution teardown cancelled the task (see `ExecutionState::tear_down`).
                        // Drop the future here, on the task's own stack, and then the task's
                        // task-local values, as the task does when its future finishes.
                        *slot.borrow_mut() = None;
                        ExecutionState::drop_task_locals();
                        break;
                    }
                }
            }),
            stack_size,
            id,
            name,
            clock,
            parent_span_id,
            schedule_len,
            tag,
            parent_task_id,
            signature,
        );
        task.future = Some(weak_slot);
        task
    }

    /// Whether the task has not started running (see `ExecutionState::tear_down`).
    pub(crate) fn never_ran(&self) -> bool {
        self.continuation.as_ref().is_some_and(|c| c.borrow().never_ran())
    }

    /// Whether the task is suspended in the middle of its function, and can be resumed.
    pub(crate) fn suspended(&self) -> bool {
        self.continuation.as_ref().is_some_and(|c| c.borrow().suspended())
    }

    /// Whether this is a future task that is parked between two polls of its future (see
    /// `FutureSlot`).
    pub(crate) fn parked_between_polls(&self) -> bool {
        self.future
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|slot| !slot.is_being_polled())
    }

    /// Take the task's continuation, for execution teardown to unwind or leak the task's stack (see
    /// `ExecutionState::tear_down`). The task can switch only while teardown unwinds the stack.
    pub(crate) fn take_continuation(&mut self) -> Option<Rc<RefCell<PooledContinuation>>> {
        self.continuation.take()
    }

    /// Take what the task needs only while it can still run, now that it has finished: its
    /// continuation, and with it its stack, and any backtrace captured while it was blocked.
    /// Dropping the continuation returns it to the pool, where a task spawned later in the same
    /// execution reuses it, rather than holding the stack until execution teardown.
    ///
    /// Nothing of the user's is dropped with these. A task that ran to completion is suspended at
    /// the top of its continuation's loop with no function in it, so the continuation is reusable as
    /// it stands, and the task's function and everything it owned are already gone. What the task
    /// still holds whose destructors do run user code — its spans, its tag and its task-local
    /// values — stays for teardown to drop as the task (see `take_leftovers` and `has_locals`).
    pub(crate) fn take_stack(&mut self) -> Option<Rc<RefCell<PooledContinuation>>> {
        debug_assert!(self.finished());
        // The parked default has to go before the task's stack does (see `ParkedDefault`). A task
        // that has finished has none: `enter_task_span` takes it when the task is resumed, and only
        // a task that switches out parks one. Asserted rather than debug-asserted because dropping
        // one after the stack it points into is a use after free, and CI runs the tests in release.
        assert!(
            self.parked_default.is_none(),
            "a task that has finished cannot have parked a `tracing` default"
        );
        self.backtrace = None;
        self.lose_stack();
        self.take_continuation()
    }

    /// The task's stack is gone, once execution teardown has unwound or leaked it: the task cannot
    /// switch any more.
    pub(crate) fn lose_stack(&mut self) {
        self.yielder = std::ptr::null();
    }

    /// Returns the identifier of this task.
    pub fn id(&self) -> TaskId {
        self.id
    }

    /// Returns the identifier of the task that spawned this task.
    pub fn parent_task_id(&self) -> Option<TaskId> {
        self.parent_task_id
    }

    pub fn runnable(&self) -> bool {
        self.state == TaskState::Runnable
    }

    pub fn blocked(&self) -> bool {
        matches!(self.state, TaskState::Blocked { .. })
    }

    pub fn can_spuriously_wakeup(&self) -> bool {
        match self.state {
            TaskState::Blocked { allow_spurious_wakeups } => allow_spurious_wakeups,
            _ => false,
        }
    }

    pub fn sleeping(&self) -> bool {
        self.state == TaskState::Sleeping
    }

    pub fn finished(&self) -> bool {
        self.state == TaskState::Finished
    }

    pub fn is_detached(&self) -> bool {
        self.detached
    }

    pub fn detach(&mut self) {
        self.detached = true;
    }

    /// Wake this task so the Wrapper future can observe the abort flag on its next poll.
    pub fn abort(&mut self) {
        if self.finished() {
            return;
        }
        self.wake();
    }

    pub fn waker(&self) -> Waker {
        // A task's waker is just the task's id (see `make_waker`), so there's nothing to keep.
        make_waker(self.id)
    }

    /// Block the current thread. If `allow_spurious_wakeups` is true, then the scheduler is
    /// permitted to spuriously wake up the thread (though it will still not count as a live thread
    /// for deadlock detection purposes for as long as it remains blocked).
    pub fn block(&mut self, allow_spurious_wakeups: bool) {
        self.backtrace = if backtrace_enabled() {
            Some(Backtrace::force_capture())
        } else {
            None
        };

        assert!(self.state != TaskState::Finished);
        self.state = TaskState::Blocked { allow_spurious_wakeups };
        self.timeout = None;
    }

    /// Block the current thread, as `block(false)` does, until another task unblocks it or the wait
    /// times out.
    ///
    /// A timed wait times out only when no task can run, and the execution would otherwise
    /// deadlock: then Shuttle unblocks the tasks whose timed waits have the earliest `deadline`, and
    /// [`Task::take_timed_out`] returns true for each of them. So a timeout never takes the place of
    /// work that can still happen, and timeouts fire in the order of their deadlines.
    ///
    /// Shuttle does not interpret `deadline` otherwise: it only orders the timed waits, so the tasks
    /// that wait this way have to measure their deadlines from the same origin. Shuttle's own
    /// wrappers measure them from the start of `shuttle-time`'s clock.
    pub fn block_with_timeout(&mut self, deadline: Duration) {
        self.block(false);
        self.timeout = Some(deadline);
        self.timed_out = false;
    }

    /// The deadline of the timed wait the task is blocked in, if it is blocked in one (see
    /// [`Task::block_with_timeout`]).
    pub fn timeout(&self) -> Option<Duration> {
        match self.state {
            TaskState::Blocked { .. } => self.timeout,
            _ => None,
        }
    }

    /// Whether the task's last timed wait ended because it timed out, rather than because another
    /// task unblocked it (see [`Task::block_with_timeout`]). Clears the answer, so that a second
    /// call returns false.
    pub fn take_timed_out(&mut self) -> bool {
        std::mem::take(&mut self.timed_out)
    }

    /// Time out the task's timed wait (see [`Task::block_with_timeout`]).
    pub(crate) fn time_out(&mut self) {
        debug_assert!(self.timeout().is_some());
        self.timed_out = true;
        self.unblock();
    }

    pub fn sleep(&mut self) {
        assert!(self.state != TaskState::Finished);
        self.state = TaskState::Sleeping;
    }

    pub fn unblock(&mut self) {
        // Note we don't assert the task is blocked here. For example, a task invoking its own waker
        // will not be blocked when this is called.
        assert!(self.state != TaskState::Finished);
        self.state = TaskState::Runnable;
        // Whatever unblocked the task, it is no longer in a timed wait.
        self.timeout = None;

        // When a task gets unblocked, it's definitely no longer blocked in a call to `park`. This
        // is necessary to do here because a parked task could be spuriously woken up outside of the
        // `unpark` path. If it later becomes blocked by something else, we don't want a later
        // `unpark` to be able to unblock the task.
        self.park_state.blocked_in_park = false;
    }

    pub fn finish(&mut self) {
        assert!(self.state != TaskState::Finished);
        self.state = TaskState::Finished;
        // Only an unfinished task is ever torn down (see `FutureSlot`).
        self.future = None;
    }

    /// Make the task runnable while execution teardown drops something of the task's on the
    /// executor's stack, as the task (see `ExecutionState::tear_down`): its task-local values once
    /// its stack is gone, or a static, for which the main thread stands in. Then what destructors do
    /// to the task (block it, park it) works as in a running task, even though the task may have
    /// finished. Returns the task's state, for `stop_standing_in`.
    pub(crate) fn stand_in(&mut self) -> TaskState {
        self.park_state.blocked_in_park = false;
        std::mem::replace(&mut self.state, TaskState::Runnable)
    }

    /// Undo `stand_in`.
    pub(crate) fn stop_standing_in(&mut self, state: TaskState) {
        self.state = state;
    }

    /// Potentially put this task to sleep after it was polled by the executor, unless someone has
    /// called its waker first.
    ///
    /// A synchronous Task should never call this, because we want threads to be enabled-by-default
    /// to avoid bugs where Shuttle incorrectly omits a potential execution.
    pub fn sleep_unless_woken(&mut self) {
        let was_woken = std::mem::replace(&mut self.woken, false);
        if !was_woken {
            self.sleep();
        }
    }

    /// Forget any wake from before this poll, because the poll consumes it, as tokio's does. Then
    /// `sleep_unless_woken` sees only a wake that arrived during the poll. Call this right before
    /// each poll of the task's outermost poll loop (see `PollLoop`).
    pub fn start_poll(&mut self) {
        self.woken = false;
    }

    /// Start a `block_on` on this task, which must be the current task, and return its poll loop.
    ///
    /// A `block_on` that starts while the task polls a future runs inside that poll, as the one of
    /// a blocking `Mutex::lock` inside a poll does. It gets a waker and a wake of its own, as a
    /// real executor's `block_on` does. In tokio, such a `block_on` blocks the thread, and the
    /// task's waker plays no part in it. So a wake of the future that the task polls doesn't end
    /// the `block_on`'s wait, and the wake that ends the wait doesn't make the task poll that
    /// future again. That poll would hide a lost wakeup of the future.
    pub(crate) fn enter_block_on(&mut self) -> PollLoop {
        if !self.polling {
            return PollLoop::Outermost;
        }
        let id = self.next_nested_poll;
        self.next_nested_poll = NestedPollId(id.0 + 1);
        self.nested_polls.push(NestedPoll { id, woken: false });
        PollLoop::Nested(id)
    }

    /// End a `block_on` that `enter_block_on` started, also when one of its polls panicked.
    pub(crate) fn exit_block_on(&mut self, poll_loop: PollLoop) {
        match poll_loop {
            PollLoop::Outermost => self.polling = false,
            PollLoop::Nested(id) => {
                // Remove the `block_on`, and any inside it that a panic didn't end. Don't panic
                // here: this runs while a panic unwinds.
                if let Some(index) = self.nested_polls.iter().rposition(|nested| nested.id == id) {
                    self.nested_polls.truncate(index);
                }
            }
        }
    }

    /// The waker for the polls of `poll_loop`. The outermost loop's is the task's waker.
    pub(crate) fn poll_loop_waker(&self, poll_loop: PollLoop) -> Waker {
        match poll_loop {
            PollLoop::Outermost => self.waker(),
            PollLoop::Nested(id) => make_nested_waker(self.id, id),
        }
    }

    /// Start a poll of `poll_loop`, and forget the loop's wake from before the poll (see
    /// `start_poll`). Call this right before each poll, and `end_poll_in` right after it.
    pub(crate) fn start_poll_in(&mut self, poll_loop: PollLoop) {
        match poll_loop {
            PollLoop::Outermost => {
                self.start_poll();
                self.polling = true;
            }
            PollLoop::Nested(id) => self.nested_poll_mut(id).woken = false,
        }
    }

    /// End a poll of `poll_loop`. If the poll returned `Pending`, put the task to sleep, unless the
    /// loop's waker was invoked during the poll.
    pub(crate) fn end_poll_in(&mut self, poll_loop: PollLoop, pending: bool) {
        match poll_loop {
            PollLoop::Outermost => {
                self.polling = false;
                if pending {
                    self.sleep_unless_woken();
                }
            }
            PollLoop::Nested(id) => {
                if pending && !std::mem::replace(&mut self.nested_poll_mut(id).woken, false) {
                    self.sleep();
                }
            }
        }
    }

    fn nested_poll_mut(&mut self, id: NestedPollId) -> &mut NestedPoll {
        self.nested_polls
            .iter_mut()
            .rev()
            .find(|nested| nested.id == id)
            .expect("a `block_on` polls only until it returns")
    }

    /// Remember that our waker has been called, and so we should not block the next time the
    /// executor tries to put us to sleep. A task that sleeps in a `block_on` inside a poll stays
    /// asleep, because only that `block_on`'s waker ends the wait (see `enter_block_on`).
    pub(super) fn wake(&mut self) {
        self.woken = true;
        if self.state == TaskState::Sleeping && self.nested_polls.is_empty() {
            self.unblock();
        }
    }

    /// Like `wake`, for the waker of the `block_on` `id` inside a poll of this task. Does nothing
    /// once that `block_on` has returned.
    pub(super) fn wake_nested(&mut self, id: NestedPollId) {
        let Some(index) = self.nested_polls.iter().rposition(|nested| nested.id == id) else {
            return;
        };
        self.nested_polls[index].woken = true;
        // The task can sleep only in its innermost `block_on`.
        if self.state == TaskState::Sleeping && index + 1 == self.nested_polls.len() {
            self.unblock();
        }
    }

    /// Register a waiter for this thread to terminate. Returns a boolean indicating whether the
    /// waiter should block or not. If false, this task has already finished, and so the waiter need
    /// not block.
    pub fn set_waiter(&mut self, waiter: TaskId) -> bool {
        assert!(
            self.waiter.is_none() || self.waiter == Some(waiter),
            "Task cannot have more than one waiter"
        );
        if self.finished() {
            false
        } else {
            self.waiter = Some(waiter);
            true
        }
    }

    pub fn take_waiter(&mut self) -> Option<TaskId> {
        self.waiter.take()
    }

    pub fn name(&self) -> Option<String> {
        self.name.clone()
    }

    /// The task's name, or `task-N` if it has none.
    pub fn display_name(&self) -> String {
        self.name().unwrap_or_else(|| format!("task-{}", self.id.0))
    }

    /// Retrieve a reference to the given thread-local storage slot.
    ///
    /// Returns Some(Err(_)) if the slot has already been destructed. Returns None if the slot has
    /// not yet been initialized.
    pub fn local<T: 'static>(&self, key: &'static LocalKey<T>) -> Option<Result<&T, AlreadyDestructedError>> {
        self.local_storage.get(key.into())
    }

    /// Initialize the given thread-local storage slot with a new value.
    ///
    /// Panics if the slot has already been initialized.
    pub fn init_local<T: 'static>(&mut self, key: &'static LocalKey<T>, value: T) {
        self.local_storage.init(key.into(), value)
    }

    /// Like `init_local`, for a slot that is destroyed after the task's other thread-local slots.
    pub fn init_local_destroyed_last<T: 'static>(&mut self, key: &'static LocalKey<T>, value: T) {
        self.local_storage.init_destructed_last(key.into(), value)
    }

    /// Whether some thread-local storage slot is still initialized.
    pub(crate) fn has_locals(&self) -> bool {
        !self.local_storage.is_empty()
    }

    /// Whether the task holds something whose destructor may run user code: a span that a `tracing`
    /// subscriber sees close, or a tag (see `ExecutionState::tear_down`).
    pub(crate) fn has_leftovers(&self) -> bool {
        self.tag.is_some() || !self.step_span.is_disabled() || self.span_stack.iter().any(|span| !span.is_disabled())
    }

    /// Take what `has_leftovers` looks for, to be dropped.
    pub(crate) fn take_leftovers(&mut self) -> impl Any {
        let step_span = std::mem::replace(&mut self.step_span, Span::none());
        (step_span, std::mem::take(&mut self.span_stack), self.tag.take())
    }

    /// Return ownership of the next still-initialized thread-local storage slot, to be used when
    /// running thread-local storage destructors.
    ///
    /// TLS destructors are a little tricky:
    /// 1. Their code can perform synchronization operations (and so require Shuttle to call back
    ///    into ExecutionState), so we can't drop them from within an ExecutionState borrow. Instead
    ///    we move the contents of a slot to the caller to be dropped outside the borrow.
    /// 2. It's valid for destructors to read other TLS slots, although destructor order is
    ///    undefined. This also means it's valid for a destructor to *initialize* another TLS slot.
    ///    To make this work, we run the destructors incrementally, so one destructor can initialize
    ///    another slot that just gets added via `init_local` like normal, and then will be
    ///    available to be popped on a future call to `pop_local`. To prevent an infinite loop, we
    ///    forbid *reinitializing* a TLS slot whose destructor has already run, or is currently
    ///    being run.
    pub fn pop_local(&mut self) -> Option<Box<dyn Any>> {
        self.local_storage.pop()
    }

    /// Park the task if its park token is unavailable. If the task blocks, then it will be woken up
    /// when the token becomes available or spuriously without consuming the token (see the
    /// documentation for [`std::thread::park`], which says that "it may also return spuriously,
    /// without consuming the token"). Returns true if the execution should switch to a different
    /// task (e.g., if the token was unavailable).
    pub fn park(&mut self) -> bool {
        assert!(
            !self.park_state.blocked_in_park,
            "task cannot park while already parked"
        );
        assert!(!self.blocked(), "task cannot park while blocked by something else");

        if self.park_state.token_available {
            self.park_state.token_available = false;
            false
        } else {
            self.park_state.blocked_in_park = true;
            self.block(true);
            true
        }
    }

    /// Make the task's park token available, and unblock the task if it was parked.
    pub fn unpark(&mut self) {
        if self.park_state.blocked_in_park {
            assert!(
                self.blocked() && self.can_spuriously_wakeup(),
                "parked tasks should be blocked"
            );
            assert!(
                !self.park_state.token_available,
                "token shouldn't be available for parked task"
            );

            self.unblock();
        } else {
            // If the thread isn't currently blocked in `park`, then make the token available. If
            // the token already is available, then this does nothing.
            self.park_state.token_available = true;
        }
    }

    pub fn get_tag(&self) -> Option<Arc<dyn Tag>> {
        self.tag.clone()
    }

    /// Sets the `tag` field of the current task.
    /// Returns the `tag` which was there previously.
    pub fn set_tag(&mut self, tag: Arc<dyn Tag>) -> Option<Arc<dyn Tag>> {
        TASK_ID_TO_TAGS.with(|cell| cell.borrow_mut().insert(self.id(), tag.clone()));
        self.tag.replace(tag)
    }

    pub fn format_for_deadlock(&self) -> String {
        use crate::backtrace_enabled;
        format!(
            "{} (task {:?}{}{}){}",
            self.name().unwrap_or_else(|| "<unknown>".to_string()),
            self.id(),
            if self.detached { ", detached" } else { "" },
            if self.sleeping() { ", pending future" } else { "" },
            match (backtrace_enabled(), &self.backtrace) {
                // `Display` prints the numbered `N: function` / `at file:line:col` layout that panics
                // use under `RUST_BACKTRACE=1`, and ends each frame with a newline.
                (true, Some(backtrace)) => format!("\nBacktrace:\n{backtrace}"),
                (true, None) => "\nBacktrace: <not captured>\n".into(),
                (false, _) => "".into(),
            }
        )
    }
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum TaskState {
    /// Available to be scheduled
    Runnable,
    /// Blocked in a synchronization operation
    Blocked { allow_spurious_wakeups: bool },
    /// A `Future` that returned `Pending` is waiting to be woken up
    Sleeping,
    /// Task has finished
    Finished,
}

/// A loop that polls a future on a task, with its own waker and wake (see `Task::enter_block_on`).
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub(crate) enum PollLoop {
    /// The task's own loop: the loop of a future task, or a `block_on` that runs outside any poll,
    /// as on a thread. Its waker is the task's waker.
    Outermost,
    /// A `block_on` that runs inside a poll of the task.
    Nested(NestedPollId),
}

/// Names a `block_on` that runs inside a poll of a task, among all the ones that run on the task.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub(crate) struct NestedPollId(usize);

/// A `block_on` that runs inside a poll of a task, and whether its waker was invoked since its
/// last poll started.
#[derive(Debug)]
struct NestedPoll {
    id: NestedPollId,
    woken: bool,
}

#[derive(PartialEq, Eq, Clone, Copy, Debug, Default)]
pub struct ParkState {
    /// Whether the task's park token is currently available. If it's available, then the next time
    /// the task calls `park`, the token will be atomically consumed and the task will continue
    /// executing. If it's not available, then the task will block until either another task makes
    /// it available with `unpark`, or a spurious wakeup occurs.
    token_available: bool,

    /// Whether the task is currently blocked in a call to `park`.
    /// Invariant: `!(token_available && blocked_in_park)`. If the token is available, then the task
    /// shouldn't be blocked in a call to `park`---the task should either have been woken up when
    /// the token became available, or never have blocked in the first place if the token was
    /// available before the call to `park`.
    blocked_in_park: bool,
}

/// A `TaskId` is a unique identifier for a task. `TaskId`s are never reused within a single
/// execution.
#[derive(PartialEq, Eq, Hash, Clone, Copy, PartialOrd, Ord)]
pub struct TaskId(pub(super) usize);

impl Debug for TaskId {
    // If the `TaskName` label is set, use that when generating the Debug string
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(name) = get_name_for_task(*self) {
            f.write_str(&format!("{:?}({})", name, self.0))
        } else {
            f.debug_tuple("TaskId").field(&self.0).finish()
        }
    }
}

impl std::fmt::Display for TaskId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl From<usize> for TaskId {
    fn from(id: usize) -> Self {
        TaskId(id)
    }
}

impl From<TaskId> for usize {
    fn from(tid: TaskId) -> usize {
        tid.0
    }
}

/// A `TaskSet` is a set of `TaskId`s but implemented efficiently as a BitVec
#[derive(PartialEq, Eq)]
pub struct TaskSet {
    tasks: BitVec,
}

impl TaskSet {
    pub const fn new() -> Self {
        Self { tasks: BitVec::EMPTY }
    }

    pub fn contains(&self, tid: TaskId) -> bool {
        // Return false if tid is outside the TaskSet
        (tid.0 < self.tasks.len()) && self.tasks[tid.0]
    }

    pub fn is_empty(&self) -> bool {
        self.tasks.iter().all(|b| !*b)
    }

    /// Add a task to the set. If the set did not have this value present, `true` is returned. If
    /// the set did have this value present, `false` is returned.
    pub fn insert(&mut self, tid: TaskId) -> bool {
        if tid.0 >= self.tasks.len() {
            self.tasks.resize(DEFAULT_INLINE_TASKS.max(1 + tid.0), false);
        }
        !std::mem::replace(&mut *self.tasks.get_mut(tid.0).unwrap(), true)
    }

    /// Removes a value from the set. Returns whether the value was present in the set.
    pub fn remove(&mut self, tid: TaskId) -> bool {
        if tid.0 >= self.tasks.len() {
            return false;
        }
        std::mem::replace(&mut self.tasks.get_mut(tid.0).unwrap(), false)
    }

    pub fn iter(&self) -> impl Iterator<Item = TaskId> + '_ {
        self.tasks
            .iter()
            .enumerate()
            .filter(|(_, b)| **b)
            .map(|(i, _)| TaskId(i))
    }
}

impl Debug for TaskSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TaskSet {{ ")?;
        for (i, t) in self.iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            write!(f, "{t:?}")?;
        }
        write!(f, " }}")
    }
}

impl<T: 'static> From<&'static LocalKey<T>> for StorageKey {
    fn from(key: &'static LocalKey<T>) -> Self {
        Self(key as *const _ as usize, 0x1)
    }
}
