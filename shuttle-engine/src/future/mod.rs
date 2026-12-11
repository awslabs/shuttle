pub mod batch_semaphore;

use crate::runtime::execution::ExecutionState;
use crate::runtime::task::{PollLoop, TaskId};
use crate::runtime::thread;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};

/// Run a future to completion on the current thread.
///
/// A `block_on` inside a poll, such as the one of a blocking `Mutex::lock`, polls with a waker of
/// its own (see `Task::enter_block_on`).
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let block_on = BlockOn::enter();
    let poll_loop = block_on.poll_loop;
    let cx = &mut Context::from_waker(&block_on.waker);

    // Note: we only switch on poll pending, since this blocks the current task. This means that *internal*
    // Shuttle futures which do not use other Shuttle primitives such as `batch_semaphore::Acquire` must
    // have a scheduling point prior to first poll if that poll will be successful and can affect other tasks.
    // For example, an uncontested acquire makes other threads block or fail try-acquires, so there must be
    // a scheduling point for scheduling completeness. For *external* futures, this is a non-issue because they
    // should use other Shuttle primitives inside of `poll` if polling can affect other threads.
    loop {
        ExecutionState::with(|state| state.current_mut().start_poll_in(poll_loop));
        let polled = future.as_mut().poll(cx);
        let pending = polled.is_pending();
        ExecutionState::with(|state| state.current_mut().end_poll_in(poll_loop, pending));
        match polled {
            Poll::Ready(result) => break result,
            Poll::Pending => thread::switch(),
        }
    }
}

/// The poll loop of a `block_on` on the current task. Dropping it ends the loop, also when a poll
/// panics.
struct BlockOn {
    task: TaskId,
    poll_loop: PollLoop,
    waker: Waker,
}

impl BlockOn {
    fn enter() -> Self {
        ExecutionState::with(|state| {
            let task = state.current_mut();
            let poll_loop = task.enter_block_on();
            Self {
                task: task.id(),
                poll_loop,
                waker: task.poll_loop_waker(poll_loop),
            }
        })
    }
}

impl Drop for BlockOn {
    fn drop(&mut self) {
        // A panic can unwind out of the poll while the execution's state is borrowed, so don't
        // panic if it is.
        let _ = ExecutionState::try_with(|state| {
            if let Some(task) = state.try_get_mut(self.task) {
                task.exit_block_on(self.poll_loop);
            }
        });
    }
}

/// Yields execution back to the scheduler.
pub async fn yield_now() {
    struct YieldNow {
        yielded: bool,
    }

    impl Future for YieldNow {
        type Output = ();

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            if self.yielded {
                return Poll::Ready(());
            }

            self.yielded = true;
            cx.waker().wake_by_ref();
            ExecutionState::request_yield();
            Poll::Pending
        }
    }

    YieldNow { yielded: false }.await
}
