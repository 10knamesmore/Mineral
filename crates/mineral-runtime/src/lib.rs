//! Each host owns its runtime. Capture a [`Spawner`] when starting a service
//! so callbacks can submit work without entering a Tokio context.

use std::io;
use std::thread;

use tokio::runtime::{Builder, Handle, Runtime as TokioRuntime, TryCurrentError};
use tokio::task::{self, JoinHandle};
use tracing::{Instrument, debug_span};

/// The host owns shutdown; cloned spawners do not keep the executor running.
pub struct Runtime {
    executor: TokioRuntime,
}

impl Runtime {
    pub fn new(name: &'static str) -> io::Result<Self> {
        let executor = Builder::new_multi_thread()
            .enable_all()
            .thread_name(name)
            .build()?;
        Ok(Self { executor })
    }

    pub fn spawner(&self) -> Spawner {
        Spawner {
            handle: self.executor.handle().clone(),
        }
    }

    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.executor.block_on(future)
    }

    /// Short-lived CLI commands may exit without waiting for blocking workers.
    pub fn shutdown_background(self) {
        self.executor.shutdown_background();
    }
}

/// Named tasks run on the captured executor. Services retain join handles for
/// work they must finish before host shutdown, such as pending session writes.
#[derive(Clone, Debug)]
pub struct Spawner {
    handle: Handle,
}

impl Spawner {
    /// Capture the executor at an async entry point.
    ///
    /// # Panics
    /// Panics outside a Tokio runtime.
    pub fn current() -> Self {
        Self {
            handle: Handle::current(),
        }
    }

    pub fn try_current() -> Result<Self, TryCurrentError> {
        Handle::try_current().map(|handle| Self { handle })
    }

    pub fn spawn<F>(&self, name: &'static str, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.handle
            .spawn(future.instrument(debug_span!("task", name)))
    }

    pub fn spawn_blocking<F, T>(&self, name: &'static str, work: F) -> JoinHandle<T>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let span = debug_span!("blocking", name);
        self.handle.spawn_blocking(move || span.in_scope(work))
    }

    /// Run a thread-affine future on the caller's active `LocalSet`.
    pub fn spawn_local<F>(name: &'static str, future: F) -> JoinHandle<F::Output>
    where
        F: Future + 'static,
        F::Output: 'static,
    {
        task::spawn_local(future.instrument(debug_span!("local", name)))
    }

    /// The caller owns the thread and its join handle, even before Tokio starts.
    pub fn spawn_thread<F, T>(name: impl Into<String>, work: F) -> io::Result<thread::JoinHandle<T>>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        thread::Builder::new().name(name.into()).spawn(work)
    }
}
