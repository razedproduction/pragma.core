use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::Duration;

use async_task::FallibleTask;
use pragma_jobs::Spawner;

use crate::AsyncError;

pub(crate) type TaskOutput<T> = Result<T, AsyncError>;

/// How often a blocked [`AsyncHandle::wait`] looks at whether the pool has stopped: nobody wakes
/// the waiter of a task that is parked on an event which never comes.
const STOP_RECHECK: Duration = Duration::from_millis(10);

/// Wakes the thread blocked in [`AsyncHandle::wait`].
struct ThreadWaker(Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

enum State<T> {
    /// The task is running (or its result has not been taken from `async-task` yet).
    Running(FallibleTask<TaskOutput<T>>),
    /// The outcome is known right away (the task was never queued).
    Ready(TaskOutput<T>),
    /// The result has been handed out.
    Taken,
}

/// A handle to an async task: [`Executor::spawn_async`](crate::Executor::spawn_async) and
/// [`Executor::unblock`](crate::Executor::unblock).
///
/// - **Dropping the handle cancels the task**: the future is dropped on the executor without waiting
///   for completion (if it is inside `poll` right now, then right after it). To let the task run to
///   completion without a handle, use [`detach`](Self::detach).
/// - The bridge into the frame is [`poll_ready`](Self::poll_ready): a non-blocking check at the start of a frame.
/// - From another async task the handle is awaited with `.await` (it implements `Future` itself).
/// - [`wait`](Self::wait) blocks the thread, but only outside pool work.
///
/// ```
/// use pragma_async::{AsyncConfig, AsyncError, Executor};
/// use pragma_jobs::{PoolConfig, ThreadPool};
///
/// let pool = ThreadPool::new(PoolConfig::default().with_workers(1))?;
/// let exec = Executor::new(&pool, AsyncConfig::default())?;
///
/// // Fire-and-forget: without `detach`, dropping the handle would cancel the task.
/// exec.spawn_async(async { /* write a save file */ }).detach();
///
/// // Blocking inside pool work is refused instead of hanging the pool.
/// let task = exec.spawn_async(async { 1 });
/// let (inside, _) = pool.join(move || task.wait(), || ())?;
/// assert_eq!(inside, Err(AsyncError::WouldBlock));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[must_use = "dropping the handle cancels the task; use detach() to let it run to completion"]
pub struct AsyncHandle<T> {
    state: State<T>,
    spawner: Spawner,
    /// The task runs on the pool workers (`spawn_async`), not in the blocking pool: once the pool
    /// has stopped, nobody is left to poll it.
    on_pool: bool,
}

// The handle does not project pinning into `T`: the result is only moved out.
impl<T> Unpin for AsyncHandle<T> {}

impl<T> std::fmt::Debug for AsyncHandle<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsyncHandle")
            .field("finished", &self.is_finished())
            .finish()
    }
}

impl<T> AsyncHandle<T> {
    /// A task on the pool workers (`spawn_async`).
    pub(crate) fn running(task: FallibleTask<TaskOutput<T>>, spawner: Spawner) -> Self {
        Self {
            state: State::Running(task),
            spawner,
            on_pool: true,
        }
    }

    /// A task in the blocking pool (`unblock`): it does not depend on the pool workers.
    pub(crate) fn blocking(task: FallibleTask<TaskOutput<T>>, spawner: Spawner) -> Self {
        Self {
            state: State::Running(task),
            spawner,
            on_pool: false,
        }
    }

    pub(crate) fn ready(result: TaskOutput<T>, spawner: Spawner) -> Self {
        Self {
            state: State::Ready(result),
            spawner,
            on_pool: false,
        }
    }

    /// Whether the task has finished (successfully, by panic or by cancellation), i.e.
    /// [`poll_ready`](Self::poll_ready) will return `Some`.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        match &self.state {
            // A stopped pool finishes its tasks by cancellation (see `poll_inner`).
            State::Running(task) => {
                task.is_finished() || (self.on_pool && self.spawner.is_stopped())
            }
            State::Ready(_) | State::Taken => true,
        }
    }

    /// A non-blocking check: `Some(result)` if the task has finished, otherwise `None`.
    ///
    /// This is the "async → frame" bridge: called, for example, at the start of a frame. The result is
    /// handed out once; a repeated call returns `Some(Err(AsyncError::Consumed))`.
    ///
    /// ```
    /// use pragma_async::{AsyncConfig, AsyncError, AsyncHandle, Executor};
    /// use pragma_jobs::{PoolConfig, ThreadPool};
    ///
    /// let pool = ThreadPool::new(PoolConfig::default().with_workers(1))?;
    /// let exec = Executor::new(&pool, AsyncConfig::default())?;
    ///
    /// // The handle lives in the game state; each frame checks it once.
    /// let mut pending: Option<AsyncHandle<Vec<u8>>> = Some(exec.unblock(|| vec![7; 4]));
    /// let mut mesh = None;
    /// while mesh.is_none() {
    ///     if let Some(result) = pending.as_mut().and_then(AsyncHandle::poll_ready) {
    ///         mesh = Some(result?);
    ///         pending = None;
    ///     }
    ///     // ... run the frame ...
    ///     std::thread::yield_now();
    /// }
    /// assert_eq!(mesh.as_deref(), Some(&[7_u8; 4][..]));
    ///
    /// let mut done = exec.spawn_async(async {});
    /// while done.poll_ready().is_none() {
    ///     std::thread::yield_now();
    /// }
    /// assert_eq!(done.poll_ready(), Some(Err(AsyncError::Consumed)));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn poll_ready(&mut self) -> Option<Result<T, AsyncError>> {
        let mut cx = Context::from_waker(Waker::noop());
        match self.poll_inner(&mut cx) {
            Poll::Ready(result) => Some(result),
            Poll::Pending => None,
        }
    }

    /// Blocks the current thread until the task finishes.
    ///
    /// Only **outside** pool work: from a worker or from a graph frame (the main thread inside
    /// `scope`/`join`) it returns [`AsyncError::WouldBlock`] without waiting, because blocking there
    /// would delay the frame, and on a single worker it would hang the pool. A loading screen
    /// between frames is an example of a valid use.
    ///
    /// If the pool stops while the task is still waiting for something (it would need the workers
    /// to continue), the wait ends with [`AsyncError::Cancelled`] instead of hanging.
    ///
    /// ```
    /// use pragma_async::{AsyncConfig, Executor};
    /// use pragma_jobs::{PoolConfig, ThreadPool};
    ///
    /// let pool = ThreadPool::new(PoolConfig::default().with_workers(1))?;
    /// let exec = Executor::new(&pool, AsyncConfig::default())?;
    /// // A loading screen: no frame is running, so the main thread may block.
    /// let config = exec.unblock(|| String::from("fullscreen = true")).wait()?;
    /// assert!(config.contains("fullscreen"));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn wait(mut self) -> Result<T, AsyncError> {
        if self.spawner.in_pool_context() {
            return Err(AsyncError::WouldBlock);
        }
        let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            if let Poll::Ready(result) = self.poll_inner(&mut cx) {
                return result;
            }
            // Normally the task's completion unparks us; the timeout is only for a stopped pool,
            // which `poll_inner` then reports as cancellation.
            thread::park_timeout(STOP_RECHECK);
        }
    }

    /// Lets go of the task: it runs to completion without a handle, and its result is discarded.
    pub fn detach(self) {
        if let State::Running(task) = self.state {
            task.detach();
        }
    }

    fn poll_inner(&mut self, cx: &mut Context<'_>) -> Poll<TaskOutput<T>> {
        // Read before the poll: a task that finished while the pool was draining is then seen as
        // finished, not as cancelled.
        let abandoned = self.on_pool && self.spawner.is_stopped();
        let result = match &mut self.state {
            State::Running(task) => match Pin::new(task).poll(cx) {
                // The workers are gone and the task is not done: it is parked on a waker that can
                // no longer schedule it. Dropping the task below cancels it and frees its future.
                Poll::Pending if abandoned => Err(AsyncError::Cancelled),
                Poll::Pending => return Poll::Pending,
                // `None`: the `Runnable` was dropped without completing, i.e. cancellation.
                Poll::Ready(output) => output.unwrap_or(Err(AsyncError::Cancelled)),
            },
            State::Ready(_) => match std::mem::replace(&mut self.state, State::Taken) {
                State::Ready(result) => result,
                State::Running(_) | State::Taken => Err(AsyncError::Consumed),
            },
            State::Taken => return Poll::Ready(Err(AsyncError::Consumed)),
        };
        self.state = State::Taken;
        Poll::Ready(result)
    }
}

impl<T> Future for AsyncHandle<T> {
    type Output = Result<T, AsyncError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.get_mut().poll_inner(cx)
    }
}
