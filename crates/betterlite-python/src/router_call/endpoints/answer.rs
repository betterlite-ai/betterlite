use super::{ConvertError, GenericOutcome, NativeErrorPayload, VALUE_ERROR, native};
use crate::router_call::messages_stream::NativeRouterMessagesStream;
use betterlite_sdk::router_generic::messages_stream::MessagesStream;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyString};

const UNSUPPORTED_PASSTHROUGH: &str =
    "the call type answered an HTTP passthrough reply the router bridge cannot carry";

#[cfg_attr(test, mutants::skip)]
pub(in crate::router_call) fn generic_answer(
    py: Python<'_>,
    outcome: GenericOutcome,
) -> PyResult<Py<PyAny>> {
    match outcome {
        GenericOutcome::Json(body) => {
            let text =
                serde_json::to_string(&body).map_err(|source| ConvertError::Encode { source })?;
            Ok(PyString::new(py, &text).into_any().unbind())
        }
        GenericOutcome::Stream(stream) => {
            let handle = Py::new(
                py,
                NativeRouterMessagesStream::from(MessagesStream::new(stream)),
            )?;
            Ok(handle.into_any())
        }
        GenericOutcome::Bytes(bytes) => Ok(PyBytes::new(py, &bytes).into_any().unbind()),
        GenericOutcome::Http(_reply) => Err(native(NativeErrorPayload::plain(
            VALUE_ERROR,
            String::from(UNSUPPORTED_PASSTHROUGH),
        ))),
    }
}
