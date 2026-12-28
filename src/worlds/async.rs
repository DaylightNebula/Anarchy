use std::{pin::Pin, task::{Context as TaskContext, Poll, Waker}};

use anarchy_macros::Resource;
use anyhow::Context;
#[cfg(not(target_arch = "wasm32"))]
use tokio::runtime::{Builder, Runtime};
#[cfg(target_arch = "wasm32")]
use tokio::task::LocalSet;
use tokio::task::JoinHandle;

use crate::World;

/// Wrapper for a tokio runtime to allow worlds to have async tasks in the world.
///
/// On wasm there is no runtime, and tasks run on the JS event loop. They only make progress
/// while the app isn't running, so return to the event loop between frames.
///
/// Fields:
/// * runtime: The runtime that tasks run on (native only)
#[derive(Resource, Debug)]
pub struct AsyncWorldTasks {
    #[cfg(not(target_arch = "wasm32"))]
    runtime: Runtime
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

        Ok(Self { runtime })
    }

    /// Create a new `AsyncWorldTasks`. Tasks share the page's only thread on wasm, so
    /// `num_threads` does nothing, and this never fails.
    #[cfg(target_arch = "wasm32")]
    pub fn new(_num_threads: usize) -> anyhow::Result<Self> { Ok(Self {}) }

    /// Submit a task to execute in the internal tokio runtime, or on the JS event loop on wasm.
    pub fn submit<F, Fut, T>(&mut self, world: World, task: F) -> AsyncTask<T>
        where F: FnOnce(World) -> Fut,
              Fut: Future<Output = T> + Send + 'static,
              T: Send + 'static
    {
        #[cfg(not(target_arch = "wasm32"))]
        let handle = self.runtime.spawn(task(world));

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
}

impl AsyncTaskCreator for World {
    fn submit_async_task<F, Fut, T>(&self, task: F) -> anyhow::Result<AsyncTask<T>>
        where F: FnOnce(World) -> Fut,
              Fut: Future<Output = T> + Send + 'static,
              T: Send + 'static
    {
        if !self.has_resource::<AsyncWorldTasks>() {
            let tasks = AsyncWorldTasks::new(2)?;
            self.init_resource_with(|| tasks);
        }

        let mut task_resource = self.resource_mut::<AsyncWorldTasks>()
            .context("Failed to get AsyncWorldTasks after insert")?;

        let task = task_resource.submit(self.clone(), task);
        Ok(task)
    }
}
