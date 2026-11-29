use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use async_trait::async_trait;
use betterlite_core::api::realtime_backend_transport::error::ClientCloseError;
use betterlite_core::api::realtime_backend_transport::protocol::RealtimeClientSocket;
use betterlite_core::api::realtime_contracts::error::WebSocketError;
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use pyo3::types::PyDict;
use pyo3_async_runtimes::TaskLocals;
use tokio::sync::oneshot;

type Outcome = PyResult<Py<PyAny>>;

// The Task one Python call produced and whether the relay stopped waiting for it: a call the loop had not started yet cancels once it has
#[derive(Default)]
struct TaskSlot {
    task: Option<Py<PyAny>>,
    abandoned: bool,
}

// One Python websocket call in flight: the loop answers through the receiver, and dropping an unanswered call cancels the Task that still runs
struct PendingCall {
    receiver: oneshot::Receiver<Outcome>,
    slot: Arc<Mutex<TaskSlot>>,
    locals: TaskLocals,
}

impl Future for PendingCall {
    type Output = Outcome;

    #[cfg_attr(test, mutants::skip)]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match Pin::new(&mut this.receiver).poll(cx) {
            Poll::Ready(Ok(outcome)) => Poll::Ready(outcome),
            Poll::Ready(Err(_error)) => Poll::Ready(Err(PyRuntimeError::new_err(
                "the realtime websocket call was not scheduled",
            ))),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for PendingCall {
    #[cfg_attr(test, mutants::skip)]
    fn drop(&mut self) {
        let task = {
            let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(task) = slot.task.take() else {
                slot.abandoned = true;
                drop(slot);
                return;
            };
            task
        };
        Python::attach(|py| {
            let bound = task.bind(py);
            let running = bound
                .call_method0(pyo3::intern!(py, "done"))
                .and_then(|done| done.is_truthy())
                .is_ok_and(|done| !done);
            if running {
                cancel(py, &self.locals, bound);
            }
        });
    }
}

// A Python websocket's three methods, each called on the loop that called _arealtime: Starlette's receive_text, send_text and close
pub(crate) struct PythonClientSocket {
    locals: TaskLocals,
    receive_text: Py<PyAny>,
    send_text: Py<PyAny>,
    close: Py<PyAny>,
    // websockets' close is idempotent, and Starlette raises once the first close sent its frame, so a repeated close stays a no-op
    closed: bool,
    // B10213's relay drops a receive whenever a backend frame wins, so the coroutine stays here until it answers and a dropped one keeps its message
    pending: Option<PendingCall>,
}

impl PythonClientSocket {
    pub(crate) const fn new(
        locals: TaskLocals,
        receive_text: Py<PyAny>,
        send_text: Py<PyAny>,
        close: Py<PyAny>,
    ) -> Self {
        Self {
            locals,
            receive_text,
            send_text,
            close,
            closed: false,
            pending: None,
        }
    }

    // The coroutine the method answers becomes a Task on the caller's loop, and the Task's result comes back through a receiver
    #[cfg_attr(test, mutants::skip)]
    fn start(
        &self,
        method: &Py<PyAny>,
        arguments: &PyArguments<'_>,
    ) -> Result<PendingCall, WebSocketError> {
        let (sender, receiver) = oneshot::channel();
        let slot = Arc::new(Mutex::new(TaskSlot::default()));
        let locals = self.locals.clone();
        let started = Python::attach(|py| -> PyResult<()> {
            let coroutine = match arguments {
                PyArguments::NoArguments => method.bind(py).call0(),
                PyArguments::Text(text) => method.bind(py).call1((*text,)),
                PyArguments::Close(code, reason) => method.bind(py).call1((*code, *reason)),
            }?;
            let callable = Py::new(
                py,
                StartCall {
                    awaitable: coroutine.unbind(),
                    slot: Arc::clone(&slot),
                    completed: Some(sender),
                    locals: locals.clone(),
                },
            )?;
            let kwargs = PyDict::new(py);
            kwargs.set_item(pyo3::intern!(py, "context"), self.locals.context(py))?;
            self.locals
                .event_loop(py)
                .call_method(
                    pyo3::intern!(py, "call_soon_threadsafe"),
                    (callable,),
                    Some(&kwargs),
                )
                .map(|_scheduled| ())
        });
        started.map_err(|error| WebSocketError {
            message: error.to_string(),
        })?;
        Ok(PendingCall {
            receiver,
            slot,
            locals,
        })
    }
}

// The arguments one websocket method takes, so the three calls share one scheduler
enum PyArguments<'args> {
    NoArguments,
    Text(&'args str),
    Close(u16, Option<&'args str>),
}

#[async_trait]
impl RealtimeClientSocket for PythonClientSocket {
    #[cfg_attr(test, mutants::skip)]
    async fn send_text(&mut self, data: &str) -> Result<(), WebSocketError> {
        let call = self.start(&self.send_text, &PyArguments::Text(data))?;
        match call.await {
            Ok(_value) => Ok(()),
            Err(error) => Err(socket_error(&error)),
        }
    }

    #[cfg_attr(test, mutants::skip)]
    async fn receive_text(&mut self) -> Result<String, WebSocketError> {
        if self.pending.is_none() {
            let started = self.start(&self.receive_text, &PyArguments::NoArguments)?;
            self.pending = Some(started);
        }
        let outcome = match self.pending.as_mut() {
            Some(call) => call.await,
            None => {
                return Err(WebSocketError {
                    message: String::from("the realtime websocket receive is missing"),
                });
            }
        };
        self.pending = None;
        match outcome {
            Ok(value) => Python::attach(|py| value.extract::<String>(py))
                .map_err(|error| socket_error(&error)),
            Err(error) => Err(socket_error(&error)),
        }
    }

    #[cfg_attr(test, mutants::skip)]
    async fn close(&mut self, code: u16, reason: Option<&str>) -> Result<(), ClientCloseError> {
        if self.closed {
            return Ok(());
        }
        match self.start(&self.close, &PyArguments::Close(code, reason)) {
            Ok(call) => match call.await {
                Ok(_value) => {
                    self.closed = true;
                    Ok(())
                }
                Err(error) => Err(close_error(&error)),
            },
            Err(error) => Err(ClientCloseError::Other {
                message: error.message,
            }),
        }
    }
}

// Schedules one coroutine on the caller's loop, keeping the Task so a dropped call can cancel it
#[pyclass]
struct StartCall {
    awaitable: Py<PyAny>,
    slot: Arc<Mutex<TaskSlot>>,
    completed: Option<oneshot::Sender<Outcome>>,
    locals: TaskLocals,
}

#[cfg_attr(test, mutants::skip)]
#[pymethods]
impl StartCall {
    fn __call__(&mut self) -> PyResult<()> {
        Python::attach(|py| {
            let asyncio = py.import(pyo3::intern!(py, "asyncio"))?;
            let task = asyncio
                .getattr(pyo3::intern!(py, "ensure_future"))?
                .call1((self.awaitable.bind(py),))?;
            let abandoned = {
                let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
                slot.task = Some(task.clone().unbind());
                slot.abandoned
            };
            task.call_method1(
                pyo3::intern!(py, "add_done_callback"),
                (CompleteCall {
                    completed: self.completed.take(),
                },),
            )?;
            if abandoned {
                cancel(py, &self.locals, &task);
            }
            Ok(())
        })
    }
}

// The Task's done callback: its result, or the exception it raised, goes back to the awaiting Rust future
#[pyclass]
struct CompleteCall {
    completed: Option<oneshot::Sender<Outcome>>,
}

#[cfg_attr(test, mutants::skip)]
#[pymethods]
impl CompleteCall {
    fn __call__(&mut self, task: &Bound<'_, PyAny>) {
        let outcome = match task.call_method0(pyo3::intern!(task.py(), "result")) {
            Ok(value) => Ok(value.unbind()),
            Err(error) => Err(error),
        };
        if let Some(sender) = self.completed.take() {
            let _sent = sender.send(outcome);
        }
    }
}

// asyncio's loop calls Task.cancel from its own thread, with the caller's context, and a loop that already closed has nothing to cancel
#[cfg_attr(test, mutants::skip)]
fn cancel(py: Python<'_>, locals: &TaskLocals, task: &Bound<'_, PyAny>) {
    let Ok(awaited) = task.getattr(pyo3::intern!(py, "cancel")) else {
        return;
    };
    let kwargs = PyDict::new(py);
    if kwargs
        .set_item(pyo3::intern!(py, "context"), locals.context(py))
        .is_err()
    {
        return;
    }
    let _scheduled = locals.event_loop(py).call_method(
        pyo3::intern!(py, "call_soon_threadsafe"),
        (awaited,),
        Some(&kwargs),
    );
}

#[cfg_attr(test, mutants::skip)]
fn socket_error(error: &PyErr) -> WebSocketError {
    WebSocketError {
        message: error.to_string(),
    }
}

// LiteLLM tells a RuntimeError apart from every other close failure, because only a completed or already-closing socket is safe to ignore
#[cfg_attr(test, mutants::skip)]
fn close_error(error: &PyErr) -> ClientCloseError {
    let message = error.to_string();
    if Python::attach(|py| error.is_instance_of::<PyRuntimeError>(py)) {
        ClientCloseError::Runtime { message }
    } else {
        ClientCloseError::Other { message }
    }
}
