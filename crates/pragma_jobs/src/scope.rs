use std::cell::Cell;
use std::marker::PhantomData;
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Arc, Mutex, PoisonError};

use pragma_sync::__private::{StackSlot, TaskScope};

use crate::pool::{
    Job, Shared, enter, help_once, inherited_priority, join_as_participant, with_priority,
};
use crate::{Grain, JobError, Priority, ThreadPool};

/// The outcome of the two `join` branches: a panic of `a` takes precedence; `b` without a result was cancelled.
fn join_result<RA, RB>(
    (ra, rb): (std::thread::Result<RA>, Option<std::thread::Result<RB>>),
) -> Result<(RA, RB), JobError> {
    let ra = ra.map_err(|payload| JobError::panicked("join a", &*payload))?;
    match rb {
        Some(Ok(rb)) => Ok((ra, rb)),
        Some(Err(payload)) => Err(JobError::panicked("join b", &*payload)),
        None => Err(JobError::cancelled("join b")),
    }
}

/// A `tracing` span (level `TRACE`) and a puffin scope for the duration of pool operation `$op`.
/// The span fields are evaluated only if the level is enabled.
macro_rules! observe {
    ($pool:expr, $op:literal) => {
        let _span = tracing::trace_span!(
            $op,
            priority = inherited_priority().as_str(),
            worker = $pool.current_worker_index(),
        )
        .entered();
        #[cfg(feature = "puffin")]
        puffin::profile_scope!($op);
    };
}

/// How many `parallel_*` splits (nested `join`s) may sit on one thread's stack. Every split level
/// keeps a `join` frame until both halves return, and a thread waiting in a `join` runs other work
/// on top of the same stack, so the nesting adds up across `parallel_*` calls inside each other.
/// Past this limit the remaining chunks of a range are spawned into a scope instead: that
/// allocates, but holds no further frames. `Grain::Auto` needs at most 7 levels (128 chunks).
const MAX_SPLIT_DEPTH: usize = 32;

thread_local! {
    /// `parallel_*` split levels on this thread's stack right now.
    static SPLIT_DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// One split level on this thread's stack; restores the count on unwinding too.
struct SplitDepth;

impl SplitDepth {
    /// `None`: the limit is reached, do not nest another `join`.
    fn enter() -> Option<Self> {
        SPLIT_DEPTH
            .try_with(|depth| {
                let current = depth.get();
                (current < MAX_SPLIT_DEPTH).then(|| {
                    depth.set(current.saturating_add(1));
                    Self
                })
            })
            .ok()
            .flatten()
    }
}

impl Drop for SplitDepth {
    fn drop(&mut self) {
        let _ = SPLIT_DEPTH.try_with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// One `parallel_*` call: the range of chunks is halved recursively through `join` (stack jobs,
/// DECISIONS #30, #48), so splitting allocates nothing per chunk and reaches the workers in
/// log-depth. The chunk boundaries are those of `chunks_mut(size)`: a split point is always a
/// multiple of `size` from the start of the slice.
struct Split<'a, F> {
    pool: &'a ThreadPool,
    /// The chunk task name (labels, watchdog, `JobError::Panicked`).
    name: &'static str,
    size: usize,
    /// The priority every chunk runs with, as with `scope` (inherited from the caller).
    priority: Priority,
    f: &'a F,
    /// The error of the chunk with the lowest offset.
    first_error: Mutex<Option<(usize, JobError)>>,
}

impl<F> Split<'_, F> {
    fn record(&self, offset: usize, error: JobError) {
        let mut slot = self
            .first_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if slot.as_ref().is_none_or(|(prev, _)| offset < *prev) {
            *slot = Some((offset, error));
        }
    }

    fn into_result(self) -> Result<(), JobError> {
        self.first_error
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .map_or(Ok(()), |(_, error)| Err(error))
    }

    /// Processes `items` (whose first element has index `offset`): one chunk here, more split
    /// in two halves, the second offered to thieves.
    fn run<T>(&self, items: &mut [T], offset: usize)
    where
        T: Send,
        F: Fn(usize, &mut [T]) + Sync,
    {
        let chunks = items.len().div_ceil(self.size);
        if chunks <= 1 {
            if !items.is_empty() {
                self.chunk(offset, items);
            }
            return;
        }
        let Some(_depth) = SplitDepth::enter() else {
            return self.spawn_chunks(items, offset);
        };
        let mid = (chunks / 2).saturating_mul(self.size);
        let Some((left, right)) = items.split_at_mut_checked(mid) else {
            return self.spawn_chunks(items, offset);
        };
        let right_offset = offset.saturating_add(mid);
        let halves = self
            .pool
            .join(|| self.run(left, offset), || self.run(right, right_offset));
        // A chunk catches its own panic, so this is only a `b` cancelled by a pool shutdown.
        if let Err(error) = halves {
            self.record(right_offset, error);
        }
    }

    /// Runs one chunk with the call's priority and label; a panic is recorded, not propagated.
    fn chunk<T>(&self, offset: usize, chunk: &mut [T])
    where
        F: Fn(usize, &mut [T]),
    {
        let f = self.f;
        let labeled = || {
            with_priority(self.priority, || {
                crate::labeled("scope", self.name, || f(offset, chunk));
            });
        };
        if let Err(payload) = panic::catch_unwind(AssertUnwindSafe(labeled)) {
            self.record(offset, JobError::panicked(self.name, &*payload));
        }
    }

    /// The fallback past [`MAX_SPLIT_DEPTH`]: every chunk of `items` is a scope task.
    fn spawn_chunks<T>(&self, items: &mut [T], offset: usize)
    where
        T: Send,
        F: Fn(usize, &mut [T]) + Sync,
    {
        let f = self.f;
        let (name, size) = (self.name, self.size);
        let spawned = self.pool.scope_named(name, move |s| {
            let mut start = offset;
            for chunk in items.chunks_mut(size) {
                let at = start;
                start = start.saturating_add(chunk.len());
                s.spawn_named(name, move || f(at, chunk));
            }
        });
        if let Err(error) = spawned {
            self.record(offset, error);
        }
    }
}

/// Scope data: everything is borrowed from `scope_named`, so the scope neither allocates nor
/// touches the `Arc<Shared>` reference count shared by all threads.
#[derive(Clone, Copy)]
pub(crate) struct ScopeData<'a> {
    shared: &'a Arc<Shared>,
    priority: Priority,
    first_error: &'a Mutex<Option<JobError>>,
}

impl ScopeData<'_> {
    fn record(&self, error: JobError) {
        let mut slot = self
            .first_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(error);
        }
    }
}

/// A scope of tasks that may borrow the caller's data (see [`ThreadPool::scope`]).
///
/// `Copy`: it is passed into closures by value, so tasks can spawn new tasks
/// in the same scope.
///
/// ```
/// use pragma_jobs::{PoolConfig, ThreadPool};
/// use std::sync::atomic::{AtomicUsize, Ordering};
///
/// let pool = ThreadPool::new(PoolConfig::default().with_workers(2))?;
/// let counter = AtomicUsize::new(0);
/// let visited = &counter;
/// pool.scope(|s| {
///     for _ in 0..4 {
///         // `s` is `Copy`: a task can spawn more tasks into the same scope.
///         s.spawn(move || {
///             visited.fetch_add(1, Ordering::Relaxed);
///             s.spawn(move || {
///                 visited.fetch_add(1, Ordering::Relaxed);
///             });
///         });
///     }
/// })?;
/// assert_eq!(counter.into_inner(), 8); // `scope` waited for the nested tasks too
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct Scope<'scope, 'env: 'scope> {
    inner: &'scope TaskScope<'scope, 'env, ScopeData<'scope>>,
    env: PhantomData<&'env mut &'env ()>,
}

impl Clone for Scope<'_, '_> {
    fn clone(&self) -> Self {
        *self
    }
}

impl Copy for Scope<'_, '_> {}

impl std::fmt::Debug for Scope<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scope")
            .field("pending", &self.inner.pending())
            .finish_non_exhaustive()
    }
}

impl<'scope> Scope<'scope, '_> {
    /// Spawns a scope task. A task panic is caught; the first one
    /// is returned from [`ThreadPool::scope`] as an error.
    ///
    /// See the [`Scope`] example; for a fixed slice, [`ThreadPool::parallel_for`] does the
    /// splitting for you.
    pub fn spawn<F>(&self, f: F)
    where
        F: FnOnce() + Send + 'scope,
    {
        self.spawn_named("scope task", f);
    }

    pub(crate) fn spawn_named<F>(&self, name: &'static str, f: F)
    where
        F: FnOnce() + Send + 'scope,
    {
        let data: ScopeData<'scope> = *self.inner.data();
        let task = self.inner.task(move || {
            let labeled = || crate::labeled("scope", name, f);
            if let Err(payload) = panic::catch_unwind(AssertUnwindSafe(labeled)) {
                data.record(JobError::panicked(name, &*payload));
            }
        });
        data.shared.push(Job::Scoped(task), data.priority);
    }

    /// A task from a slot on the caller's stack, with no allocation. It does not catch panics:
    /// the closure in the slot must do that itself.
    fn spawn_slot<F>(&self, slot: &'scope StackSlot<F>)
    where
        F: FnOnce() + Send + 'scope,
    {
        let data: ScopeData<'scope> = *self.inner.data();
        if let Some(task) = self.inner.task_in(slot) {
            data.shared.push(Job::Scoped(task), data.priority);
        }
    }
}

impl ThreadPool {
    /// A scope of tasks that borrow data (no `'static` needed).
    ///
    /// Returns only when all tasks of the scope have finished; while waiting it runs
    /// pool work. A panic in `f` or in any task gives `Err(JobError::Panicked)`
    /// (the first one caught is returned); the other tasks still run to completion.
    ///
    /// Tasks inherit the priority of the calling task; outside the pool (the main thread) they are
    /// [`Priority::Frame`], and subtasks of a [`Priority::Background`] task are
    /// [`Priority::Normal`] (so they do not wait for the background limit their parent holds).
    /// The same applies to `join` and `parallel_*`.
    ///
    /// ```
    /// use pragma_jobs::{JobError, PoolConfig, ThreadPool};
    ///
    /// let pool = ThreadPool::new(PoolConfig::default().with_workers(2))?;
    /// let positions = vec![1.0_f32; 256];
    /// let mut velocities = vec![0.0_f32; 256];
    ///
    /// let total = pool.scope(|s| {
    ///     // Disjoint mutable borrows of the caller's data, no `Arc`, no `'static`.
    ///     for (pos, vel) in positions.chunks(64).zip(velocities.chunks_mut(64)) {
    ///         s.spawn(move || vel.iter_mut().zip(pos).for_each(|(v, p)| *v = -p));
    ///     }
    ///     positions.len() // the value returned by the scope body
    /// })?;
    /// assert_eq!(total, 256);
    /// assert!(velocities.iter().all(|&v| v == -1.0));
    ///
    /// // One task panics: the scope still waits for the rest, then reports the panic.
    /// let result = pool.scope(|s| {
    ///     s.spawn(|| panic!("bad chunk"));
    ///     s.spawn(|| ());
    /// });
    /// assert!(matches!(result, Err(JobError::Panicked { .. })));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn scope<'env, F, R>(&self, f: F) -> Result<R, JobError>
    where
        F: for<'scope> FnOnce(Scope<'scope, 'env>) -> R,
    {
        observe!(self, "scope");
        self.scope_named("scope", f)
    }

    pub(crate) fn scope_named<'env, F, R>(&self, name: &'static str, f: F) -> Result<R, JobError>
    where
        F: for<'scope> FnOnce(Scope<'scope, 'env>) -> R,
    {
        let first_error = Mutex::new(None);
        let shared = &self.shared;
        let data = ScopeData {
            shared,
            priority: inherited_priority(),
            first_error: &first_error,
        };
        let body = enter(shared, || {
            pragma_sync::__private::scope(
                data,
                |inner| {
                    panic::catch_unwind(AssertUnwindSafe(|| {
                        f(Scope {
                            inner,
                            env: PhantomData,
                        })
                    }))
                },
                || help_once(shared, false),
            )
        });
        match body {
            Err(payload) => Err(JobError::panicked(name, &*payload)),
            Ok(value) => first_error
                .into_inner()
                .unwrap_or_else(PoisonError::into_inner)
                .map_or(Ok(value), Err),
        }
    }
    /// Fork-join: `a` runs on the current thread, `b` in the pool (or here too, if nobody
    /// stole it). Nested `join`s do not deadlock with any number of workers.
    ///
    /// `join` does not allocate; it is the cheapest way to split recursive work in two. If both
    /// branches panic, the panic of `a` is returned.
    ///
    /// ```
    /// use pragma_jobs::ThreadPool;
    ///
    /// fn sum(pool: &ThreadPool, data: &[u64]) -> u64 {
    ///     if data.len() <= 1024 {
    ///         return data.iter().sum();
    ///     }
    ///     let (left, right) = data.split_at(data.len() / 2);
    ///     let (a, b) = pool.join(|| sum(pool, left), || sum(pool, right)).unwrap_or((0, 0));
    ///     a + b
    /// }
    ///
    /// let pool = ThreadPool::new(pragma_jobs::PoolConfig::default().with_workers(1))?;
    /// let data: Vec<u64> = (1..=100_000).collect();
    /// assert_eq!(sum(&pool, &data), 5_000_050_000); // nested joins on one worker do not deadlock
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn join<A, B, RA, RB>(&self, a: A, b: B) -> Result<(RA, RB), JobError>
    where
        A: FnOnce() -> RA,
        B: FnOnce() -> RB + Send,
        RB: Send,
    {
        // The hot path: already a pool participant (a nested `join`, a graph task).
        let (a, b) = match join_as_participant(&self.shared, a, b) {
            Ok(branches) => return join_result(branches),
            Err(branches) => branches,
        };
        // An external thread: take a slot and retry; without a free slot, go through a scope.
        enter(&self.shared, move || {
            match join_as_participant(&self.shared, a, b) {
                Ok(branches) => join_result(branches),
                Err((a, b)) => self.join_scoped(a, b),
            }
        })
    }

    /// `join` for a thread outside the pool with no free external slot: `b` is a scope task
    /// (through the global queue), and the wait is on the scope counter.
    fn join_scoped<A, B, RA, RB>(&self, a: A, b: B) -> Result<(RA, RB), JobError>
    where
        A: FnOnce() -> RA,
        B: FnOnce() -> RB + Send,
        RB: Send,
    {
        let mut rb = None;
        // `b` lives on this function's stack: `join` does not allocate (the hot path of nested
        // parallelism). A panic of `b` is caught right here and reported below.
        let slot = StackSlot::new(|| rb = Some(panic::catch_unwind(AssertUnwindSafe(b))));
        let ra = self.scope_named("join a", |s| {
            s.spawn_slot(&slot);
            a()
        });
        drop(slot);
        let ra = ra?;
        match rb {
            Some(Ok(rb)) => Ok((ra, rb)),
            Some(Err(payload)) => Err(JobError::panicked("join b", &*payload)),
            None => Err(JobError::cancelled("join b")),
        }
    }

    /// Applies `f` to every element in parallel.
    ///
    /// The slice is split into chunks by `grain` (see [`Grain`]); a panic in any element is
    /// returned as [`JobError::Panicked`] after all chunks have finished.
    ///
    /// ```
    /// use pragma_jobs::{Grain, PoolConfig, ThreadPool};
    ///
    /// let pool = ThreadPool::new(PoolConfig::default().with_workers(2))?;
    /// let mut particles = vec![(0.0_f32, 1.0_f32); 10_000]; // (position, velocity)
    /// let dt = 0.5;
    /// pool.parallel_for(&mut particles, Grain::Auto, |(pos, vel)| *pos += *vel * dt)?;
    /// assert!(particles.iter().all(|&(pos, _)| pos == 0.5));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn parallel_for<T, F>(&self, items: &mut [T], grain: Grain, f: F) -> Result<(), JobError>
    where
        T: Send,
        F: Fn(&mut T) + Sync,
    {
        self.parallel_for_chunks(items, grain, |_, chunk| chunk.iter_mut().for_each(&f))
    }

    /// Processes chunks of `items` in parallel; `f` receives the offset of the chunk's first element
    /// and the chunk itself. For the split, see [`Grain`].
    ///
    /// Use it when an element needs its index, or when per-chunk setup (a scratch buffer, a lock)
    /// should be paid once per chunk rather than once per element.
    ///
    /// ```
    /// use pragma_jobs::{Grain, PoolConfig, ThreadPool};
    ///
    /// let pool = ThreadPool::new(PoolConfig::default().with_workers(2))?;
    /// let mut ids = vec![0_usize; 1000];
    /// pool.parallel_for_chunks(&mut ids, Grain::Fixed(100), |offset, chunk| {
    ///     for (i, id) in chunk.iter_mut().enumerate() {
    ///         *id = offset + i;
    ///     }
    /// })?;
    /// assert!(ids.iter().enumerate().all(|(i, &id)| i == id));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn parallel_for_chunks<T, F>(
        &self,
        items: &mut [T],
        grain: Grain,
        f: F,
    ) -> Result<(), JobError>
    where
        T: Send,
        F: Fn(usize, &mut [T]) + Sync,
    {
        observe!(self, "parallel_for");
        let size = grain.chunk_size(items.len());
        self.split("parallel_for chunk", items, size, &f)
    }

    /// Runs `f` over the chunks of `items` of `size` elements (see [`Split`]); the first error is
    /// that of the chunk with the lowest offset, reported after every chunk has finished.
    fn split<T, F>(
        &self,
        name: &'static str,
        items: &mut [T],
        size: usize,
        f: &F,
    ) -> Result<(), JobError>
    where
        T: Send,
        F: Fn(usize, &mut [T]) + Sync,
    {
        let split = Split {
            pool: self,
            name,
            size,
            priority: inherited_priority(),
            f,
            first_error: Mutex::new(None),
        };
        // Enter the pool once: the `join`s of the split then take the participant's hot path.
        enter(&self.shared, || split.run(items, 0));
        split.into_result()
    }

    /// Deterministic reduction: `map` computes the partial result of each chunk
    /// in parallel, and `combine` folds them on the calling thread **strictly in chunk order**.
    ///
    /// The split does not depend on the number of workers, so even a non-associative fold
    /// (an `f32`/`f64` sum) gives the same result on any pool. `None` means an empty input.
    ///
    /// ```
    /// use pragma_jobs::{Grain, PoolConfig, ThreadPool};
    ///
    /// let masses: Vec<f32> = (0..10_000).map(|i| 0.1 + i as f32 * 1e-3).collect();
    /// let total = |workers| -> Result<Option<f32>, Box<dyn std::error::Error>> {
    ///     let pool = ThreadPool::new(PoolConfig::default().with_workers(workers))?;
    ///     Ok(pool.parallel_reduce(&masses, Grain::Auto, |_, c| c.iter().sum::<f32>(), |a, b| a + b)?)
    /// };
    /// // Bit-identical on 1 and 4 workers, although `f32` addition is not associative.
    /// assert_eq!(total(1)?.map(f32::to_bits), total(4)?.map(f32::to_bits));
    ///
    /// let pool = ThreadPool::new(PoolConfig::default().with_workers(1))?;
    /// let empty: &[f32] = &[];
    /// assert_eq!(pool.parallel_reduce(empty, Grain::Auto, |_, c| c.len(), |a, b| a + b)?, None);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn parallel_reduce<T, R, M, C>(
        &self,
        items: &[T],
        grain: Grain,
        map: M,
        mut combine: C,
    ) -> Result<Option<R>, JobError>
    where
        T: Sync,
        R: Send,
        M: Fn(usize, &[T]) -> R + Sync,
        C: FnMut(R, R) -> R,
    {
        observe!(self, "parallel_reduce");
        let size = grain.chunk_size(items.len());
        let mut parts: Vec<Option<R>> = Vec::new();
        parts.resize_with(items.len().div_ceil(size), || None);
        // One slot per chunk, split with a chunk size of 1: slot `i` gets the result of chunk `i`.
        let map = &map;
        let len = items.len();
        self.split(
            "parallel_reduce chunk",
            &mut parts,
            1,
            &|index, slots: &mut [Option<R>]| {
                for (i, slot) in slots.iter_mut().enumerate() {
                    let start = index.saturating_add(i).saturating_mul(size);
                    let end = start.saturating_add(size).min(len);
                    if let Some(chunk) = items.get(start..end) {
                        *slot = Some(map(start, chunk));
                    }
                }
            },
        )?;
        let mut acc: Option<R> = None;
        for part in parts {
            let part = part.ok_or_else(|| JobError::cancelled("parallel_reduce chunk"))?;
            acc = Some(match acc {
                None => part,
                Some(prev) => combine(prev, part),
            });
        }
        Ok(acc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PoolConfig;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Near the split-depth limit the remaining chunks go through a scope: same chunks, same
    /// results, same error reporting.
    #[test]
    fn split_falls_back_to_scope_tasks_at_the_depth_limit() {
        let pool = ThreadPool::new(PoolConfig::default().with_workers(2)).unwrap();
        for preset in [MAX_SPLIT_DEPTH - 1, MAX_SPLIT_DEPTH] {
            SPLIT_DEPTH.with(|d| d.set(preset));
            let calls = AtomicUsize::new(0);
            let mut v: Vec<usize> = vec![0; 100];
            pool.parallel_for_chunks(&mut v, Grain::Fixed(7), |offset, chunk| {
                calls.fetch_add(1, Ordering::Relaxed);
                for (i, x) in chunk.iter_mut().enumerate() {
                    *x = offset + i;
                }
            })
            .unwrap();
            assert_eq!(calls.into_inner(), 15);
            assert!(v.iter().enumerate().all(|(i, &x)| i == x));

            let sum = pool
                .parallel_reduce(
                    &v,
                    Grain::Fixed(9),
                    |_, c| c.iter().sum::<usize>(),
                    |a, b| a + b,
                )
                .unwrap();
            assert_eq!(sum, Some(99 * 100 / 2));

            let err = pool
                .parallel_for(&mut v, Grain::Fixed(10), |x| assert!(*x != 55, "bad"))
                .unwrap_err();
            assert!(
                matches!(err, JobError::Panicked { ref job, .. } if job == "parallel_for chunk")
            );
            assert_eq!(SPLIT_DEPTH.with(Cell::get), preset);
        }
        SPLIT_DEPTH.with(|d| d.set(0));
    }
}
