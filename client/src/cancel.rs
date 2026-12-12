//! Cooperative cancellation and completion coordination for in-process
//! blocking mutations.
//!
//! Dropping a future awaiting `tokio::task::spawn_blocking` does not stop an
//! already-started blocking closure. Callers run in-process mutations inside
//! [`scope`], spawn blocking mutation closures through
//! [`spawn_blocking_mutation`], and use [`lock`] / [`is_cancelled`] before
//! committing writes. On timeout or abort, [`Cancel::cancel`] stops queued or
//! lock-waiting mutations from writing and [`Cancel::wait_settled`] waits for
//! any already-started blocking closure to exit before reporting that
//! execution has stopped.

use std::cell::RefCell;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Notify;

struct State {
    cancelled: AtomicBool,
    active: AtomicUsize,
    done: Notify,
}

impl Default for State {
    fn default() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            done: Notify::new(),
        }
    }
}

/// Shared cancellation and in-flight blocking-mutation tracker for one
/// in-process tool call.
#[derive(Clone, Default)]
pub struct Cancel {
    state: Arc<State>,
}

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    /// Mark this call cancelled. Blocking mutations waiting on [`lock`] or
    /// checking [`is_cancelled`] exit without writing.
    pub fn cancel(&self) {
        self.state.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::SeqCst)
    }

    /// Guard that marks this token cancelled when dropped unless [`CancelGuard::disarm`]
    /// is called first.
    pub fn guard(&self) -> CancelGuard {
        CancelGuard {
            cancel: Some(self.clone()),
        }
    }

    /// Wait until every blocking mutation started under this token has exited.
    pub async fn wait_settled(&self) {
        loop {
            let notified = self.state.done.notified();
            tokio::pin!(notified);
            // Register in Notify's waiter queue before checking `active` so a
            // concurrent decrement from 1 -> 0 cannot be missed.
            notified.as_mut().enable();
            if self.state.active.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }

    /// Run a blocking mutation closure tracked by this token, installing the
    /// thread-local cancel flag for the duration of the closure.
    pub async fn run_blocking<T, F>(&self, f: F) -> Result<T, tokio::task::JoinError>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let guard = InFlightGuard::enter(Arc::clone(&self.state));
        let state = Arc::clone(&self.state);
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let _scope = BlockingScope::enter(state);
            f()
        })
        .await
    }
}

/// Marks a [`Cancel`] token cancelled on drop unless disarmed.
pub struct CancelGuard {
    cancel: Option<Cancel>,
}

impl CancelGuard {
    pub fn disarm(mut self) {
        self.cancel = None;
    }
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
    }
}

struct InFlightGuard {
    state: Arc<State>,
}

impl InFlightGuard {
    fn enter(state: Arc<State>) -> Self {
        state.active.fetch_add(1, Ordering::SeqCst);
        Self { state }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.state.active.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.state.done.notify_waiters();
        }
    }
}

tokio::task_local! {
    static CURRENT: Cancel;
}

thread_local! {
    static BLOCKING: RefCell<Option<Arc<State>>> = const { RefCell::new(None) };
}

struct BlockingScope {
    prev: Option<Arc<State>>,
}

impl BlockingScope {
    fn enter(state: Arc<State>) -> Self {
        let prev = BLOCKING.with(|slot| slot.borrow_mut().replace(state));
        Self { prev }
    }
}

impl Drop for BlockingScope {
    fn drop(&mut self) {
        BLOCKING.with(|slot| *slot.borrow_mut() = self.prev.take());
    }
}

/// Run `fut` with `cancel` bound as the task-local cancellation token.
pub async fn scope<F: Future>(cancel: Cancel, fut: F) -> F::Output {
    CURRENT.scope(cancel, fut).await
}

/// Return the task-local cancellation token, if any.
pub fn current() -> Option<Cancel> {
    CURRENT.try_with(Clone::clone).ok()
}

/// Spawn a blocking mutation closure, tracking it under the current task-local
/// [`Cancel`] token when present.
pub async fn spawn_blocking_mutation<T, F>(f: F) -> Result<T, tokio::task::JoinError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    match current() {
        Some(cancel) => cancel.run_blocking(f).await,
        None => tokio::task::spawn_blocking(f).await,
    }
}

/// Whether the blocking mutation currently running on this thread has been
/// cancelled. Always `false` outside a [`spawn_blocking_mutation`] scope.
pub fn is_cancelled() -> bool {
    BLOCKING.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|state| state.cancelled.load(Ordering::SeqCst))
    })
}

fn has_token() -> bool {
    BLOCKING.with(|slot| slot.borrow().is_some())
}

/// Acquire an exclusive advisory file lock, aborting with
/// `ErrorKind::Interrupted` if the active blocking mutation is cancelled while
/// waiting on a contended lock.
pub fn lock(file: &std::fs::File) -> std::io::Result<()> {
    if is_cancelled() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "cancelled",
        ));
    }
    // Uncontended fast path: single non-blocking syscall, zero sleep.
    match file.try_lock() {
        Ok(()) => {
            if is_cancelled() {
                let _ = file.unlock();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "cancelled",
                ));
            }
            return Ok(());
        }
        Err(std::fs::TryLockError::WouldBlock) => {}
        Err(std::fs::TryLockError::Error(e)) => return Err(e),
    }
    if !has_token() {
        return file.lock();
    }
    loop {
        if is_cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "cancelled",
            ));
        }
        match file.try_lock() {
            Ok(()) => {
                if is_cancelled() {
                    let _ = file.unlock();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "cancelled",
                    ));
                }
                return Ok(());
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        }
    }
}
