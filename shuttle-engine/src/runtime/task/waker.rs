use crate::runtime::execution::ExecutionState;
use crate::runtime::task::{NestedPollId, Task, TaskId};
use std::sync::Arc;
use std::task::{RawWaker, RawWakerVTable, Wake, Waker};

// Safety: the `RawWaker` interface is unsafe because it requires manually enforcing resource
// management contracts on each method in the vtable:
// * `clone` should create an additional RawWaker, including creating all the resources required
// * `wake` should consume the waker it was invoked on and release its resources
// * `wake_by_ref` is like `wake` but does not consume or release the resources
// * `drop` releases all the resources associated with a waker
// Our wakers don't have any resources associated with them -- the `data` pointer's bits are just
// the task ID -- so all these safety requirements are trivial.

/// Create a `Waker` that will make the given `task_id` runnable when invoked.
pub fn make_waker(task_id: TaskId) -> Waker {
    // We stash the task ID into the bits of the `data` pointer that all the vtable method below
    // receive as an argument.
    let data = task_id.0 as *const ();
    // Safety: see above
    unsafe { Waker::from_raw(RawWaker::new(data, &RAW_WAKER_VTABLE)) }
}

/// Create the `Waker` of the `block_on` `id` that runs inside a poll of the task `task_id` (see
/// `Task::enter_block_on`). It wakes only that `block_on`, and only until it returns.
pub(super) fn make_nested_waker(task_id: TaskId, id: NestedPollId) -> Waker {
    Waker::from(Arc::new(NestedWaker { task_id, id }))
}

struct NestedWaker {
    task_id: TaskId,
    id: NestedPollId,
}

impl Wake for NestedWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        with_waiter(self.task_id, |waiter| waiter.wake_nested(self.id));
    }
}

/// Run `f` on the task `task_id` that a waker wakes, unless the waker can no longer wake it.
fn with_waiter(task_id: TaskId, f: impl FnOnce(&mut Task)) {
    ExecutionState::with(|state| {
        // While execution teardown tears a task down, it is the current task, so the execution
        // isn't finished, and wakers work (see `ExecutionState::tear_down`).
        if state.is_finished() {
            return;
        }

        // A waker can outlive its execution (in a `static`, say), and then names a task of another one.
        let Some(waiter) = state.try_get_mut(task_id) else {
            return;
        };

        if waiter.finished() {
            return;
        }

        f(waiter);
    });
}

unsafe fn raw_waker_clone(data: *const ()) -> RawWaker {
    // No resources associated with our wakers, so just duplicate the pointer
    RawWaker::new(data, &RAW_WAKER_VTABLE)
}

unsafe fn raw_waker_wake(data: *const ()) {
    with_waiter(TaskId::from(data as usize), Task::wake);
}

unsafe fn raw_waker_wake_by_ref(data: *const ()) {
    // Our wakers have no resources associated with then, so `wake` and `wake_by_ref` are the same
    raw_waker_wake(data);
}

unsafe fn raw_waker_drop(_data: *const ()) {
    // No resources associated with our wakers, so nothing to do on drop
}

const RAW_WAKER_VTABLE: RawWakerVTable =
    RawWakerVTable::new(raw_waker_clone, raw_waker_wake, raw_waker_wake_by_ref, raw_waker_drop);
