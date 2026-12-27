use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_provider::operation::OperationError;
use betterlite_pyhost::blocking_work::WorkTracker;
use betterlite_pyhost::call_error::CallError;
use betterlite_pyhost::callable_handle::CallableHandle;
use betterlite_pyhost::hook_object::HookError;
use betterlite_pyhost::host::PythonHost;
use betterlite_server_management::python_hooks::slots::LoadedHook;
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream};
use pyo3::{Py, PyAny};

use super::failure;
use super::keywords::dumped;

pub(super) type Chunks = BoxStream<'static, Result<ProviderChunk, OperationError>>;

// CustomStreamWrapper pulls the handler's async iterator one __anext__ at a time, each under the deployment's timeout
struct Pulled {
    next: CallableHandle,
    host: PythonHost,
    tracker: Arc<WorkTracker>,
    deadline: Duration,
    ended: bool,
}

pub(super) fn pulled(
    hook: &LoadedHook,
    iterator: Py<PyAny>,
    deadline: Duration,
) -> Result<Chunks, OperationError> {
    let host = &hook.host;
    let next = CallableHandle::new(host, iterator)
        .and_then(|handle| handle.attr(host, "__anext__"))
        .map_err(|error| failure(host, HookError::Call(error)))?;
    let state = Pulled {
        next,
        host: host.clone(),
        tracker: Arc::clone(&hook.tracker),
        deadline,
        ended: false,
    };
    Ok(stream::unfold(state, next_chunk).boxed())
}

async fn next_chunk(mut pulled: Pulled) -> Option<(Result<ProviderChunk, OperationError>, Pulled)> {
    if pulled.ended {
        return None;
    }
    let answer = pulled
        .next
        .call_raw(
            &pulled.host,
            &pulled.tracker,
            pulled.deadline,
            Vec::new(),
            BTreeMap::new(),
        )
        .await;
    let item = match answer {
        Ok(chunk) => {
            dumped(&pulled.host, &chunk, None).map(|value| ProviderChunk::Json(Box::new(value)))
        }
        // the iterator ends with the StopAsyncIteration its awaited __anext__ raises
        Err(CallError::Python(raised)) if raised.type_name == "StopAsyncIteration" => return None,
        Err(error) => Err(failure(&pulled.host, HookError::Call(error))),
    };
    pulled.ended = item.is_err();
    Some((item, pulled))
}
