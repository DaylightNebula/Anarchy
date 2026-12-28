use std::{pin::Pin, task::{Context as TaskContext, Poll, Waker}};

use anarchy_macros::Resource;
use anyhow::Context;
use tokio::{runtime::{Builder, Handle, Runtime}, task::JoinHandle};

use crate::World;

/// Wrapper for a tokio runtime to allow worlds to have async tasks in the world.
#[derive(Resource, Debug)]
pub struct AsyncWorldTasks {
    runtime: Runtime
}

impl AsyncWorldTasks {
    /// Create a new `AsyncWorldTasks` with a maximum number of threads the runtime may use.
    pub fn new(num_threads: usize) -> anyhow::Result<Self> {
        let runtime = Builder::new_multi_thread()
            .worker_threads(num_threads)
            .max_blocking_threads(num_threads)
            .thread_name("async-worker-tasks")
            .enable_all()
            .build()?;

        Ok(Self { runtime })
    }

    /// Submit a task to execute in the internal tokio runtime.
    pub fn submit<F, Fut, T>(&mut self, world: World, task: F) -> AsyncTask<T>
        where F: FnOnce(World) -> Fut,
              Fut: Future<Output = T> + Send + 'static,
              T: Send + 'static
    {
        let handle = self.runtime.spawn(task(world));
        AsyncTask { handle: Some(handle), runtime: self.runtime.handle().clone() }
    }
}

/// A wrapper around a join handle for an async task to provide a simple
/// API to work with async tasks submitted to `AyncWorldTasks`.
pub struct AsyncTask<T> {
    handle: Option<JoinHandle<T>>,
    runtime: Handle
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

    /// Join this task to a running thread.  Do not call from
    /// another async task.
    pub fn join(self) -> anyhow::Result<T> {
        let handle = self.handle.context("async task handle has gone missing")?;
        self.runtime.block_on(handle)
            .context("async task panicked or was cancelled")
    }

    /// Take the task's result if it has finished, without blocking.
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
