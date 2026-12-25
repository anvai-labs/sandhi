//! The bridge from Rust futures to Python awaitables, with a shutdown barrier.
//!
//! `pyo3-async-runtimes` sets the result of an awaitable from a Tokio thread that attaches to
//! Python. CPython does not wait for such a thread when it finalizes: up to 3.13 it ends the
//! thread at its next attempt to take the GIL, and unwinding then releases Python objects with
//! no thread state. The process prints the right answer and exits with SIGSEGV.
//!
//! The barrier runs through `atexit`, before the interpreter tears anything down. It drops the
//! Rust work still pending and waits until no thread of the bridge can touch Python again. Every
//! awaitable of this module must therefore come from [`future_into_py`] here.
//!
//! Only the main interpreter gets the barrier, because its end is the end of the process. Python
//! also ignores the hook if the first import happens while the exit handlers already run.

use std::future::Future;
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures_util::future::select;
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use pyo3_async_runtimes::generic::{self, ContextExt, JoinError, Runtime};
use pyo3_async_runtimes::tokio::get_runtime;
use pyo3_async_runtimes::TaskLocals;
use tokio::sync::Notify;

/// Calls into the bridge, tasks and completions that may still touch Python.
static PENDING: AtomicUsize = AtomicUsize::new(0);
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
static STOP: Notify = Notify::const_new();
/// Set by [`runtime`].
static RUNTIME_USED: AtomicBool = AtomicBool::new(false);
/// Set in a forked child whose parent had started the runtime: its threads do not exist here.
static RUNTIME_LOST: AtomicBool = AtomicBool::new(false);

/// Draining takes milliseconds. The bound keeps an unforeseen stall from hanging the exit.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// One unit of [`PENDING`], for as long as it lives.
struct Pending;

impl Pending {
    fn start() -> Self {
        PENDING.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        PENDING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The Tokio runtime. Every use goes through here, so that a fork knows whether it was started.
pub(crate) fn runtime() -> &'static tokio::runtime::Runtime {
    RUNTIME_USED.store(true, Ordering::SeqCst);
    get_runtime()
}

/// Resolves once [`shutdown`] has begun.
async fn stopped() {
    // Created before the check, so a notification sent between the two is not lost.
    let notified = STOP.notified();
    if !SHUTTING_DOWN.load(Ordering::SeqCst) {
        notified.await;
    }
}

/// The Tokio runtime of `pyo3-async-runtimes`, with its tasks and completions counted.
struct TrackedRuntime;

struct TrackedJoinError(tokio::task::JoinError);

impl JoinError for TrackedJoinError {
    fn is_panic(&self) -> bool {
        self.0.is_panic()
    }

    fn into_panic(self) -> Box<dyn std::any::Any + Send + 'static> {
        self.0.into_panic()
    }
}

struct TrackedJoinHandle(tokio::task::JoinHandle<()>);

impl Future for TrackedJoinHandle {
    type Output = Result<(), TrackedJoinError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(cx).map_err(TrackedJoinError)
    }
}

impl Runtime for TrackedRuntime {
    type JoinError = TrackedJoinError;
    type JoinHandle = TrackedJoinHandle;

    fn spawn<F>(fut: F) -> Self::JoinHandle
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let pending = Pending::start();
        TrackedJoinHandle(runtime().spawn(async move {
            // Declared first, so it is released after everything the task owns.
            let _pending = pending;
            // On shutdown the task is dropped where it waits, without attaching to Python.
            // PyO3 defers the reference counts until `shutdown` attaches again.
            select(pin!(fut), pin!(stopped())).await;
        }))
    }

    fn spawn_blocking<F>(f: F) -> Self::JoinHandle
    where
        F: FnOnce() + Send + 'static,
    {
        let pending = Pending::start();
        TrackedJoinHandle(runtime().spawn_blocking(move || {
            let _pending = pending;
            f();
        }))
    }
}

/// The futures of this binding never call back into Python, so no task reads the locals.
impl ContextExt for TrackedRuntime {
    fn scope<F, R>(_locals: TaskLocals, fut: F) -> Pin<Box<dyn Future<Output = R> + Send>>
    where
        F: Future<Output = R> + Send + 'static,
    {
        Box::pin(fut)
    }

    fn get_task_locals() -> Option<TaskLocals> {
        None
    }
}

/// `pyo3_async_runtimes::tokio::future_into_py` behind the shutdown barrier. It refuses new work
/// once the interpreter has begun to exit.
pub(crate) fn future_into_py<'py, F, T>(py: Python<'py>, fut: F) -> PyResult<Bound<'py, PyAny>>
where
    F: Future<Output = PyResult<T>> + Send + 'static,
    T: for<'a> IntoPyObject<'a> + Send + 'static,
{
    // Counted before the check: a daemon thread can lose the GIL between here and the spawn.
    let _pending = Pending::start();
    if is_shutting_down() {
        return Err(PyRuntimeError::new_err(
            "Sandhi accepts no new calls while the Python interpreter exits",
        ));
    }
    let locals = generic::get_current_locals::<TrackedRuntime>(py)?;
    generic::future_into_py_with_locals::<TrackedRuntime, _, T>(py, locals, fut)
}

/// Whether the exit has begun, so that [`future_into_py`] would refuse.
pub(crate) fn is_shutting_down() -> bool {
    SHUTTING_DOWN.load(Ordering::SeqCst)
}

/// Install the barrier when the module is loaded.
pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = m.py();
    m.add_function(wrap_pyfunction!(_pending_completions, m)?)?;
    // SAFETY: this thread is attached, so it has a current interpreter.
    let interpreter =
        unsafe { pyo3::ffi::PyInterpreterState_GetID(pyo3::ffi::PyInterpreterState_Get()) };
    if interpreter != 0 {
        return Ok(());
    }
    py.import("atexit")?
        .call_method1("register", (wrap_pyfunction!(shutdown, py)?,))?;
    let os = py.import("os")?;
    if os.hasattr("register_at_fork")? {
        let kwargs = pyo3::types::PyDict::new(py);
        kwargs.set_item("after_in_child", wrap_pyfunction!(forget_parent_work, py)?)?;
        os.call_method("register_at_fork", (), Some(&kwargs))?;
    }
    Ok(())
}

/// Drop the pending Rust work and wait until none of it can touch Python.
#[pyfunction]
fn shutdown(py: Python<'_>) {
    SHUTTING_DOWN.store(true, Ordering::SeqCst);
    if RUNTIME_LOST.load(Ordering::SeqCst) || PENDING.load(Ordering::SeqCst) == 0 {
        return;
    }
    STOP.notify_waiters();
    // Completions already submitted need the GIL to finish.
    py.detach(|| {
        let deadline = Instant::now() + DRAIN_TIMEOUT;
        while PENDING.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
    });
}

/// A forked child inherits the count but not the Tokio threads that would bring it to zero.
#[pyfunction]
fn forget_parent_work() {
    PENDING.store(0, Ordering::SeqCst);
    if RUNTIME_USED.load(Ordering::SeqCst) {
        RUNTIME_LOST.store(true, Ordering::SeqCst);
    }
}

/// Work the barrier would wait for. For tests.
#[pyfunction]
fn _pending_completions() -> usize {
    PENDING.load(Ordering::SeqCst)
}
