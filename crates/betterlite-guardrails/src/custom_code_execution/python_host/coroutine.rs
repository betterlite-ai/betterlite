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
use super::error::{Raised, catch_panic, checked, classify, guard_operation};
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
    wrapper: Option<Py<PyIterator>>,
    phase: Option<Phase>,
}

impl Unpin for CoroutineDriver {}

impl CoroutineDriver {
    #[must_use]
    pub(crate) fn new(runtime: Arc<Runtime>, wrapper: Py<PyIterator>, py: Python<'_>) -> Self {
        Self {
            runtime,
            wrapper: Some(wrapper),
            phase: Some(Phase::Send(py.None())),
        }
    }

    #[must_use]
    pub(crate) fn direct(runtime: Arc<Runtime>, future: PrimitiveFuture) -> Self {
        Self {
            runtime,
            wrapper: None,
            phase: Some(Phase::Await(future)),
        }
    }

    fn advance(&mut self, cx: &mut Context<'_>) -> Step {
        let Some(phase) = self.phase.take() else {
            return Step::Pending;
        };
        match phase {
            Phase::Send(value) => self.send_value(&value),
            Phase::Await(future) => self.poll_awaited(future, cx),
        }
    }

    fn send_value(&mut self, value: &Py<PyAny>) -> Step {
        let Some(wrapper) = &self.wrapper else {
            return Step::Ready(Err(SandboxError::Failed(RuntimeFailure {
                message: "a direct HTTP guardrail cannot resume a coroutine".to_owned(),
            })));
        };
        match send_step(&self.runtime, wrapper, value) {
            Ok(SendOutcome::Await(future)) => {
                self.phase = Some(Phase::Await(future));
                Step::Continue
            }
            Ok(SendOutcome::Done(guardrail)) => Step::Ready(Ok(guardrail)),
            Err(error) => Step::Ready(Err(error)),
        }
    }

    fn poll_awaited(&mut self, mut future: PrimitiveFuture, cx: &mut Context<'_>) -> Step {
        let polled = match catch_panic(|| future.as_mut().poll(cx)) {
            Ok(completed) => completed,
            Err(exit) => return Step::Ready(Err(SandboxError::Exit(exit))),
        };
        match polled {
            Poll::Pending => {
                self.phase = Some(Phase::Await(future));
                Step::Pending
            }
            Poll::Ready(result) => {
                if self.wrapper.is_none() {
                    return Step::Ready(primitive_guardrail(&self.runtime, &result));
                }
                match primitive_object(&self.runtime, &result) {
                    Ok(object) => {
                        self.phase = Some(Phase::Send(object));
                        Step::Continue
                    }
                    Err(error) => Step::Ready(Err(error)),
                }
            }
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

fn send_step(
    runtime: &Runtime,
    wrapper: &Py<PyIterator>,
    value: &Py<PyAny>,
) -> Result<SendOutcome, SandboxError<RuntimeFailure>> {
    guard_operation(|| {
        runtime.host.attach(|py| -> Result<SendOutcome, Raised> {
            let sent = checked(
                py,
                &runtime.interrupted,
                wrapper.bind(py).send(value.bind(py)),
            )?;
            match sent {
                PySendResult::Next(yielded) => take_http_future(&yielded),
                PySendResult::Return(result) => {
                    let guardrail = guardrail_from_object(&result).map_err(Raised::Decode)?;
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

fn primitive_object(
    runtime: &Runtime,
    outcome: &Result<PrimitiveOutput, PrimitiveError>,
) -> Result<Py<PyAny>, SandboxError<RuntimeFailure>> {
    match outcome {
        Ok(output) => guard_operation(|| {
            runtime.host.attach(|py| {
                output_to_object(py, output)
                    .map_err(|error| classify(py, &runtime.interrupted, &error))
            })
        }),
        Err(error) => Err(SandboxError::Failed(RuntimeFailure {
            message: error.to_string(),
        })),
    }
}

fn primitive_guardrail(
    host_runtime: &Runtime,
    outcome: &Result<PrimitiveOutput, PrimitiveError>,
) -> Result<GuardrailValue, SandboxError<RuntimeFailure>> {
    let object = primitive_object(host_runtime, outcome)?;
    guard_operation(|| {
        host_runtime
            .host
            .attach(|py| guardrail_from_object(object.bind(py)).map_err(Raised::Decode))
    })
}
