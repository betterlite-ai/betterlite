use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, PoisonError};
use std::task::{Context, Poll};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use pyo3::types::iterator::PySendResult;
use pyo3::types::{PyAny, PyIterator};
use pyo3::{Bound, Py, Python};

use crate::custom_code::runtime::RuntimeFailure;
use crate::custom_code_execution::execution::error::SandboxError;
use crate::primitives::call::PrimitiveOutput;
use crate::primitives::error::PrimitiveError;

use super::call::guardrail_from_object;
use super::error::{Raised, catch_unwind_value, classify, guard_operation, python};
use super::primitives::{HttpAwaitable, PrimitiveFuture, output_to_object};
use super::runtime::Runtime;

enum Phase {
    Send(Py<PyAny>),
    Await(PrimitiveFuture),
}

enum Step {
    Continue,
    Pending,
    Ready(Result<GuardrailValue, SandboxError<RuntimeFailure>>),
}

enum SendOutcome {
    Await(PrimitiveFuture),
    Done(GuardrailValue),
}

pub(crate) struct CoroutineDriver {
    runtime: Arc<Runtime>,
    wrapper: Py<PyIterator>,
    phase: Option<Phase>,
}

impl Unpin for CoroutineDriver {}

impl CoroutineDriver {
    #[must_use]
    pub(crate) fn new(runtime: Arc<Runtime>, wrapper: Py<PyIterator>, py: Python<'_>) -> Self {
        Self {
            runtime,
            wrapper,
            phase: Some(Phase::Send(py.None())),
        }
    }

    fn advance(&mut self, cx: &mut Context<'_>) -> Step {
        let Some(phase) = self.phase.take() else {
            return Step::Pending;
        };
        match phase {
            Phase::Send(value) => self.send_value(&value),
            Phase::Await(future) => self.poll_future(future, cx),
        }
    }

    fn send_value(&mut self, value: &Py<PyAny>) -> Step {
        match send_step(&self.runtime, &self.wrapper, value) {
            Ok(SendOutcome::Await(future)) => {
                self.phase = Some(Phase::Await(future));
                Step::Continue
            }
            Ok(SendOutcome::Done(guardrail)) => Step::Ready(Ok(guardrail)),
            Err(error) => Step::Ready(Err(error)),
        }
    }

    fn poll_future(&mut self, mut future: PrimitiveFuture, cx: &mut Context<'_>) -> Step {
        let polled = match catch_unwind_value(|| future.as_mut().poll(cx)) {
            Ok(polled) => polled,
            Err(exit) => return Step::Ready(Err(SandboxError::Exit(exit))),
        };
        match polled {
            Poll::Pending => {
                self.phase = Some(Phase::Await(future));
                Step::Pending
            }
            Poll::Ready(output) => match await_step(&self.runtime, &output) {
                Ok(object) => {
                    self.phase = Some(Phase::Send(object));
                    Step::Continue
                }
                Err(error) => Step::Ready(Err(error)),
            },
        }
    }
}

impl Future for CoroutineDriver {
    type Output = Result<GuardrailValue, SandboxError<RuntimeFailure>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        loop {
            match this.advance(cx) {
                Step::Continue => {}
                Step::Pending => return Poll::Pending,
                Step::Ready(output) => return Poll::Ready(output),
            }
        }
    }
}

pub(crate) struct HttpDriver {
    runtime: Arc<Runtime>,
    future: PrimitiveFuture,
}

impl Unpin for HttpDriver {}

impl HttpDriver {
    #[must_use]
    pub(crate) const fn new(runtime: Arc<Runtime>, future: PrimitiveFuture) -> Self {
        Self { runtime, future }
    }
}

impl Future for HttpDriver {
    type Output = Result<GuardrailValue, SandboxError<RuntimeFailure>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let polled = match catch_unwind_value(|| this.future.as_mut().poll(cx)) {
            Ok(polled) => polled,
            Err(exit) => return Poll::Ready(Err(SandboxError::Exit(exit))),
        };
        match polled {
            Poll::Pending => Poll::Pending,
            Poll::Ready(result) => Poll::Ready(await_primitive_value(&this.runtime, &result)),
        }
    }
}

fn send_step(
    runtime: &Runtime,
    wrapper: &Py<PyIterator>,
    value: &Py<PyAny>,
) -> Result<SendOutcome, SandboxError<RuntimeFailure>> {
    guard_operation(|| {
        runtime.host.attach(|py| -> Result<SendOutcome, Raised> {
            let sent = python(
                py,
                &runtime.interrupted,
                wrapper.bind(py).send(value.bind(py)),
            )?;
            match sent {
                PySendResult::Next(yielded) => take_http_future(&yielded),
                PySendResult::Return(result) => {
                    let guardrail = guardrail_from_object(&result).map_err(Raised::Failed)?;
                    Ok(SendOutcome::Done(guardrail))
                }
            }
        })
    })
}

fn take_http_future(yielded: &Bound<'_, PyAny>) -> Result<SendOutcome, Raised> {
    let Ok(awaitable) = yielded.cast::<HttpAwaitable>() else {
        return Err(Raised::Failed(
            "custom code awaited a value that is not an HTTP primitive".to_owned(),
        ));
    };
    let future = awaitable
        .borrow()
        .pending
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
        .ok_or_else(|| {
            Raised::Failed("custom code awaited an HTTP primitive more than once".to_owned())
        })?;
    Ok(SendOutcome::Await(future))
}

fn await_step(
    runtime: &Runtime,
    result: &Result<PrimitiveOutput, PrimitiveError>,
) -> Result<Py<PyAny>, SandboxError<RuntimeFailure>> {
    match result {
        Ok(output) => output_object(runtime, output),
        Err(error) => Err(SandboxError::Failed(RuntimeFailure {
            message: error.to_string(),
        })),
    }
}

fn output_object(
    runtime: &Runtime,
    output: &PrimitiveOutput,
) -> Result<Py<PyAny>, SandboxError<RuntimeFailure>> {
    guard_operation(|| {
        runtime.host.attach(|py| {
            output_to_object(py, output).map_err(|error| classify(py, &runtime.interrupted, &error))
        })
    })
}

fn await_primitive_value(
    runtime: &Runtime,
    result: &Result<PrimitiveOutput, PrimitiveError>,
) -> Result<GuardrailValue, SandboxError<RuntimeFailure>> {
    match result {
        Ok(output) => guard_operation(|| {
            runtime.host.attach(|py| -> Result<GuardrailValue, Raised> {
                let object = output_to_object(py, output)
                    .map_err(|error| classify(py, &runtime.interrupted, &error))?;
                guardrail_from_object(object.bind(py)).map_err(Raised::Failed)
            })
        }),
        Err(error) => Err(SandboxError::Failed(RuntimeFailure {
            message: error.to_string(),
        })),
    }
}
