use std::{pin::Pin, task::{Context as TaskContext, Poll, Waker}};

use anarchy_macros::Resource;
use anyhow::Context;
#[cfg(not(target_arch = "wasm32"))]
use tokio::runtime::{Builder, Handle, Runtime};
#[cfg(target_arch = "wasm32")]
use tokio::task::LocalSet;
use tokio::task::JoinHandle;
pub use tokio_util::sync::CancellationToken;
#[cfg(not(target_arch = "wasm32"))]
use tokio_util::task::TaskTracker;

use crate::World;

/// Wrapper for a tokio runtime to allow worlds to have async tasks in the world.
///
/// On wasm there is no runtime, and tasks run on the JS event loop. They only make progress
/// while the app isn't running, so return to the event loop between frames.
///
/// Fields:
/// * handle: The runtime that tasks run on (native only)
/// * owned: That runtime, if it was made by `new` and so stops with this (native only)
/// * tracker: Counts the submitted tasks that are still open (native only)
/// * shutdown: Cancelled once tasks are asked to finish
#[derive(Resource, Debug)]
pub struct AsyncWorldTasks {
    #[cfg(not(target_arch = "wasm32"))]
    handle: Handle,
    #[cfg(not(target_arch = "wasm32"))]
    owned: Option<Runtime>,
    #[cfg(not(target_arch = "wasm32"))]
    tracker: TaskTracker,
    shutdown: CancellationToken
}

impl AsyncWorldTasks {
    /// Create a new `AsyncWorldTasks` with a maximum number of threads the runtime may use.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new(num_threads: usize) -> anyhow::Result<Self> {
        let runtime = Builder::new_multi_thread()
            .worker_threads(num_threads)
            .max_blocking_threads(num_threads)
            .thread_name("async-worker-tasks")
            .enable_all()
            .build()?;

        let mut tasks = Self::from_handle(runtime.handle().clone());
        tasks.owned = Some(runtime);
        Ok(tasks)
    }

    /// Create a new `AsyncWorldTasks` that runs its tasks on a runtime owned by someone else.
    ///
    /// That runtime must outlive the tasks. Dropping this asks them to finish, but doesn't
    /// stop them.
    ///
    /// # Parameters
    /// * handle: The runtime to run tasks on.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn from_handle(handle: Handle) -> Self {
        Self { handle, owned: None, tracker: TaskTracker::new(), shutdown: CancellationToken::new() }
    }

    /// Create a new `AsyncWorldTasks`. Tasks share the page's only thread on wasm, so
    /// `num_threads` does nothing, and this never fails.
    #[cfg(target_arch = "wasm32")]
    pub fn new(_num_threads: usize) -> anyhow::Result<Self> {
        Ok(Self { shutdown: CancellationToken::new() })
    }

    /// Submit a task to execute in the internal tokio runtime, or on the JS event loop on wasm.
    pub fn submit<F, Fut, T>(&mut self, world: World, task: F) -> AsyncTask<T>
        where F: FnOnce(World) -> Fut,
              Fut: Future<Output = T> + Send + 'static,
              T: Send + 'static
    {
        #[cfg(not(target_arch = "wasm32"))]
        let handle = self.tracker.spawn_on(task(world), &self.handle);

        // the JS event loop drives the task, as wasm has no worker threads
        #[cfg(target_arch = "wasm32")]
        let handle = {
            let local = LocalSet::new();
            let handle = local.spawn_local(task(world));
            wasm_bindgen_futures::spawn_local(local);
            handle
        };

        AsyncTask { handle: Some(handle) }
    }

    /// The number of submitted tasks that haven't finished yet, including ones whose
    /// `AsyncTask` was dropped. Native only, as nothing can wait for tasks on wasm.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_tasks(&self) -> usize {
        self.tracker.len()
    }

    /// Asks every task to finish, by cancelling the token `shutdown_token` returns.
    ///
    /// Tasks that don't watch the token aren't affected, and tasks can still be submitted.
    /// This can't be undone, but calling it again does nothing.
    pub fn request_shutdown(&self) { self.shutdown.cancel(); }

    /// Returns a token that is cancelled when tasks are asked to finish.
    ///
    /// A task that runs until it is told to stop should watch this. Use its `child_token` to
    /// also be able to stop some tasks early. Cancelling the token itself asks every task to
    /// finish, like `request_shutdown`.
    pub fn shutdown_token(&self) -> CancellationToken { self.shutdown.clone() }
}

impl Drop for AsyncWorldTasks {
    /// Asks tasks to finish, and stops the runtime if this owns it.
    fn drop(&mut self) {
        self.shutdown.cancel();

        // tokio panics if a runtime is dropped normally in async code
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(runtime) = self.owned.take()
            && Handle::try_current().is_ok() { runtime.shutdown_background(); }
    }
}

/// A wrapper around a join handle for an async task to provide a simple
/// API to work with async tasks submitted to `AsyncWorldTasks`.
///
/// Fields:
/// * handle: The running task, or `None` once its result was taken
pub struct AsyncTask<T> {
    handle: Option<JoinHandle<T>>
}

impl <T> AsyncTask<T> {
    /// Check if a task is complete.
    pub fn is_finished(&self) -> bool {
        self.handle.as_ref().is_none_or(|handle| handle.is_finished())
    }

    /// Cancel this task.  Do not call from another async task.
    pub fn cancel(&self) {
        if let Some(handle) = &self.handle { handle.abort(); }
    }

    /// Take the task's result if it has finished, without blocking.
    ///
    /// Returns `None` while the task is still running, and always after its result has been
    /// taken, so stop calling this once it returns `Some`. Calling it from a system on each
    /// run is the usual way to collect a result on any target.
    ///
    /// There is no blocking join, as blocking would stop tasks from ever finishing on wasm.
    /// In async code, `.await` the task instead. On native, a thread can also wait like this:
    ///
    /// ```ignore-wasm32
    /// use std::{thread::sleep, time::Duration};
    /// use anarchy::*;
    ///
    /// let world = World::default();
    /// let mut task = world.submit_async_task(|_world| async { 1 + 2 })?;
    ///
    /// let result = loop {
    ///     if let Some(result) = task.try_join() { break result }
    ///     sleep(Duration::from_millis(1));
    /// };
    /// assert_eq!(result?, 3);
    /// # anyhow::Ok(())
    /// ```
    ///
    /// Don't wait like that on wasm, or inside an async task, where it holds up other tasks.
    ///
    /// # Errors
    /// * The task was cancelled.
    /// * The task panicked. On wasm, a panic normally aborts the whole module instead.
    pub fn try_join(&mut self) -> Option<anyhow::Result<T>> {
        let handle = self.handle.as_mut()?;

        // poll once without registering to be woken
        let mut cx = TaskContext::from_waker(Waker::noop());
        let Poll::Ready(result) = Pin::new(handle).poll(&mut cx) else {
            return None;
        };

        // a finished handle panics if polled again, so drop it
        self.handle = None;
        Some(result.context("async task panicked or was cancelled"))
    }
}

impl<T: Send + 'static> IntoFuture for AsyncTask<T> {
    type Output = anyhow::Result<T>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send>>;

    /// Wait for the task from async code, with the same errors as `try_join`.
    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            self.handle
                .context("async task result was already taken")?
                .await
                .context("async task panicked or was cancelled")
        })
    }
}

/// Standard trait for something that can submit async tasks.
pub trait AsyncTaskCreator {
    /// Submit an async task to the implementor.
    ///
    /// The future must be `Send` on every target. JS futures aren't, so on wasm wrap them in
    /// something like `send_wrapper::SendWrapper` before awaiting them in a task.
    fn submit_async_task<F, Fut, T>(&self, task: F) -> anyhow::Result<AsyncTask<T>>
        where F: FnOnce(World) -> Fut,
              Fut: Future<Output = T> + Send + 'static,
              T: Send + 'static;

    /// Get the token that is cancelled when tasks are asked to finish, see
    /// `AsyncWorldTasks::shutdown_token`. Long running tasks should stop once it is.
    ///
    /// # Errors
    /// * The runtime for async tasks doesn't exist yet and can't be started.
    fn shutdown_token(&self) -> anyhow::Result<CancellationToken>;
}

/// Adds an `AsyncWorldTasks` with 2 threads to the world, unless it already has one.
fn init_async_tasks(world: &World) -> anyhow::Result<()> {
    if !world.has_resource::<AsyncWorldTasks>() {
        let tasks = AsyncWorldTasks::new(2)?;
        world.init_resource_with(|| tasks);
    }
    Ok(())
}

impl AsyncTaskCreator for World {
    fn submit_async_task<F, Fut, T>(&self, task: F) -> anyhow::Result<AsyncTask<T>>
        where F: FnOnce(World) -> Fut,
              Fut: Future<Output = T> + Send + 'static,
              T: Send + 'static
    {
        init_async_tasks(self)?;

        let mut task_resource = self.resource_mut::<AsyncWorldTasks>()
            .context("Failed to get AsyncWorldTasks after insert")?;

        let task = task_resource.submit(self.clone(), task);
        Ok(task)
    }

    fn shutdown_token(&self) -> anyhow::Result<CancellationToken> {
        init_async_tasks(self)?;

        let tasks = self.resource::<AsyncWorldTasks>()
            .context("Failed to get AsyncWorldTasks after insert")?;
        Ok(tasks.shutdown_token())
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::{thread::sleep, time::{Duration, Instant}};

    use super::*;

    /// Waits for the world to have `count` open tasks.
    fn wait_for_open_tasks(world: &World, count: usize) -> anyhow::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let open = world.resource::<AsyncWorldTasks>()?.open_tasks();
            if open == count { return Ok(()) }
            anyhow::ensure!(Instant::now() < deadline, "{open} tasks are open, not {count}");
            sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn open_tasks_counts_dropped_handles_until_they_finish() -> anyhow::Result<()> {
        let world = World::default();
        let release = CancellationToken::new();
        for _ in 0..3 {
            let release = release.clone();
            drop(world.submit_async_task(|_world| async move { release.cancelled().await })?);
        }
        assert_eq!(world.resource::<AsyncWorldTasks>()?.open_tasks(), 3);

        release.cancel();
        wait_for_open_tasks(&world, 0)
    }

    #[test]
    fn request_shutdown_lets_watching_tasks_clean_up() -> anyhow::Result<()> {
        let world = World::default();
        let shutdown = world.shutdown_token()?;
        let mut watching = world.submit_async_task(|_world| async move {
            shutdown.cancelled().await;
            "cleaned up"
        })?;
        let ignoring = world.submit_async_task(|_world| std::future::pending::<()>())?;
        assert!(watching.try_join().is_none());

        // only the task that ignores the token is left
        world.resource::<AsyncWorldTasks>()?.request_shutdown();
        wait_for_open_tasks(&world, 1)?;

        // a task stops counting as open just before its result can be read
        while !watching.is_finished() { sleep(Duration::from_millis(1)); }
        assert_eq!(watching.try_join().context("task is still running")??, "cleaned up");
        assert!(!ignoring.is_finished());

        // tasks that start late see the request too
        assert!(world.shutdown_token()?.is_cancelled());
        ignoring.cancel();
        wait_for_open_tasks(&world, 0)
    }

    /// Makes a world whose tasks run on the returned runtime.
    fn shared() -> anyhow::Result<(Runtime, World)> {
        let runtime = Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let world = World::default();
        world.insert_resource(AsyncWorldTasks::from_handle(runtime.handle().clone()));
        Ok((runtime, world))
    }

    #[test]
    fn from_handle_only_counts_its_own_tasks() -> anyhow::Result<()> {
        let (runtime, world) = shared()?;
        runtime.spawn(std::future::pending::<()>());

        // the runtime's own task above isn't counted
        let release = CancellationToken::new();
        let task = release.clone();
        world.submit_async_task(|_world| async move { task.cancelled().await })?;
        assert_eq!(world.resource::<AsyncWorldTasks>()?.open_tasks(), 1);
        release.cancel();
        wait_for_open_tasks(&world, 0)
    }

    #[test]
    fn dropping_the_world_asks_shared_tasks_to_finish() -> anyhow::Result<()> {
        let (runtime, world) = shared()?;
        let shutdown = world.shutdown_token()?;
        let task = world.submit_async_task(|_world| async move { shutdown.cancelled().await })?;
        drop(world);
        runtime.block_on(async { task.await })
    }

    #[test]
    fn world_can_be_dropped_in_async_code() -> anyhow::Result<()> {
        let runtime = Runtime::new()?;
        runtime.block_on(async {
            let world = World::default();
            world.submit_async_task(|_world| async {})?;
            drop(world);
            anyhow::Ok(())
        })
    }

    #[test]
    fn child_tokens_stop_without_a_shutdown() -> anyhow::Result<()> {
        let world = World::default();
        let child = world.shutdown_token()?.child_token();
        child.cancel();
        assert!(!world.shutdown_token()?.is_cancelled());

        let child = world.shutdown_token()?.child_token();
        world.resource::<AsyncWorldTasks>()?.request_shutdown();
        assert!(child.is_cancelled());
        Ok(())
    }
}
