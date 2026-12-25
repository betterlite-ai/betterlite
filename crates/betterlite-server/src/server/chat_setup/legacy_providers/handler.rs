mod chunks;
mod keywords;
mod tests;

use std::sync::Arc;
use std::time::{Duration, Instant};

use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::embedding::{EmbeddingError, EmbeddingRequest, EmbeddingResponse};
use betterlite_provider::legacy_dispatch::custom::custom_chat_llm_router;
use betterlite_provider::legacy_dispatch::custom::handler::HandlerArguments;
use betterlite_provider::operation::{ChatCompletion, OperationError, OperationResult};
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::regional_host_dispatch::gateway::RegionalResult;
use betterlite_provider::stream_frames::WrapperSource;
use betterlite_pyhost::blocking_work::WorkError;
use betterlite_pyhost::call_error::{CallError as PythonCallError, PythonError};
use betterlite_pyhost::hook_object::{HookError, RawMethodCall};
use betterlite_pyhost::host::PythonHost;
use betterlite_server_management::python_hooks::slots::LoadedHook;
use betterlite_streaming::provider_chunk_decode::chunk::ProviderKind;
use http::HeaderMap;
use pyo3::types::PyAnyMethods as _;
use pyo3::{Py, PyAny};

use super::LegacyProviders;
use crate::server::chat_setup::provider_call::embedding::embedding_error;
use crate::server::chat_setup::provider_call::{CallError, chat_error};

use self::keywords::{Arm, dumped, keywords};

// the entry main.py's custom_provider_map loop picks, and the deployment inputs it serves
struct Selected<'legacy> {
    provider: String,
    hook: &'legacy LoadedHook,
    inputs: Deployment,
}

// what a chat handler returned, beside the call it answered
struct Reply<'legacy> {
    selected: Selected<'legacy>,
    arguments: HandlerArguments,
    returned: Py<PyAny>,
}

// _complete_custom_providers returns the handler's ModelResponse as the completion
pub(crate) async fn chat(
    legacy: Option<&Arc<LegacyProviders>>,
    missing: OperationError,
    deployment: &ChatDeployment,
    request: &ChatRequest,
) -> Result<(OperationResult, HeaderMap, Duration), CallError<ChatError>> {
    let started = Instant::now();
    let reply = chat_reply(legacy, missing, deployment, request)
        .await
        .map_err(chat_error)?;
    let host = &reply.selected.hook.host;
    let response: ChatResponse =
        dumped(host, &reply.returned, request.model.as_deref()).map_err(chat_error)?;
    let completion = ChatCompletion::OpenAi(Box::new(response.for_client(None)));
    Ok((
        OperationResult::Chat(completion),
        HeaderMap::new(),
        started.elapsed(),
    ))
}

// stream is True here, so CustomStreamWrapper reads the async iterator astreaming returned
pub(crate) async fn stream(
    legacy: Option<&Arc<LegacyProviders>>,
    missing: OperationError,
    deployment: &ChatDeployment,
    request: &ChatRequest,
) -> Result<(OperationResult, HeaderMap), CallError<ChatError>> {
    let reply = chat_reply(legacy, missing, deployment, request)
        .await
        .map_err(chat_error)?;
    let arguments = &reply.arguments;
    let hook = reply.selected.hook;
    let chunks = chunks::pulled(hook, reply.returned, arguments.timeout).map_err(chat_error)?;
    let source = WrapperSource {
        provider: &reply.selected.provider,
        kind: ProviderKind::Custom,
        request,
        model: &arguments.model,
    };
    let frames = RegionalResult::Stream(source.frames(chunks));
    Ok((OperationResult::Regional(frames), HeaderMap::new()))
}

// main.py L7274-L7296: the proxy's embedding call always takes the aembedding method
pub(crate) async fn embed(
    legacy: Option<&Arc<LegacyProviders>>,
    missing: OperationError,
    deployment: &ChatDeployment,
    request: &EmbeddingRequest,
) -> Result<(EmbeddingResponse, HeaderMap, Duration), CallError<EmbeddingError>> {
    let started = Instant::now();
    let selected = select_handler(legacy, missing, deployment).map_err(embedding_error)?;
    let arguments =
        HandlerArguments::embedding(request, &selected.inputs).map_err(embedding_error)?;
    let returned = called(&selected, "aembedding", &arguments, Arm::Embedding)
        .await
        .map_err(embedding_error)?;
    let host = &selected.hook.host;
    let response = dumped(host, &returned, request.model.as_deref()).map_err(embedding_error)?;
    Ok((response, HeaderMap::new(), started.elapsed()))
}

// the proxy always calls acompletion, so the router picks by the request's stream alone
async fn chat_reply<'legacy>(
    legacy: Option<&'legacy Arc<LegacyProviders>>,
    missing: OperationError,
    deployment: &ChatDeployment,
    request: &ChatRequest,
) -> Result<Reply<'legacy>, OperationError> {
    let selected = select_handler(legacy, missing, deployment)?;
    let arguments = HandlerArguments::chat(request, &selected.inputs)?;
    let method = custom_chat_llm_router(true, Some(request.stream));
    let returned = called(&selected, method.name(), &arguments, Arm::Chat).await?;
    Ok(Reply {
        selected,
        arguments,
        returned,
    })
}

// a caller with no Shared holds no handlers, so the adapter error stands
fn select_handler<'legacy>(
    legacy: Option<&'legacy Arc<LegacyProviders>>,
    missing: OperationError,
    deployment: &ChatDeployment,
) -> Result<Selected<'legacy>, OperationError> {
    let Some(all) = legacy else {
        return Err(missing);
    };
    let (provider, hook) = all.custom_handler(missing)?;
    let mut inputs = Deployment::from_chat(deployment);
    inputs.legacy = all.inputs(deployment);
    // get_llm_provider splits the registered prefix off, so the handler sees my-model for my-llm/my-model
    let prefix = format!("{provider}/");
    if let Some(bare) = inputs.model.strip_prefix(&prefix).map(str::to_owned) {
        inputs.model = bare;
    }
    Ok(Selected {
        provider,
        hook,
        inputs,
    })
}

// LiteLLM passes timeout to the handler but never bounds the call; the interpreter pool needs a deadline for every job
async fn called(
    selected: &Selected<'_>,
    method: &str,
    arguments: &HandlerArguments,
    arm: Arm,
) -> Result<Py<PyAny>, OperationError> {
    let hook = selected.hook;
    let host = &hook.host;
    let kwargs = host
        .attach(|py| {
            keywords(py, arguments, &selected.provider, arm)
                .map_err(|error| PythonError::from_pyerr(py, &error))
        })
        .map_err(|raised| failure(host, HookError::Python(raised)))?;
    let call = RawMethodCall {
        name: method,
        args: Vec::new(),
        kwargs,
    };
    hook.object
        .call_method_raw(host, &hook.tracker, arguments.timeout, call)
        .await
        .map_err(|error| failure(host, error))
}

// exception_type keeps the status_code a raised exception carries, as CustomLLMError's does, and any other failure is a 500
fn failure(host: &PythonHost, error: HookError) -> OperationError {
    let raised = match error {
        HookError::Call(
            PythonCallError::TimedOut { .. } | PythonCallError::Work(WorkError::TimedOut { .. }),
        ) => return OperationError::Timeout,
        HookError::Python(raised) | HookError::Call(PythonCallError::Python(raised)) => raised,
        other @ (HookError::NoSuchMethod { .. }
        | HookError::NotClass { .. }
        | HookError::ArgumentsNotObject { .. }
        | HookError::Call(
            PythonCallError::Value(_)
            | PythonCallError::Work(
                WorkError::ShuttingDown
                | WorkError::Closed { .. }
                | WorkError::Panicked(_)
                | WorkError::Cancelled,
            ),
        )) => return raised_status(500, other.to_string()),
    };
    let status = host.attach(|py| {
        let code = raised.raised.bind(py).getattr("status_code").ok()?;
        code.extract::<u16>().ok()
    });
    raised_status(status.unwrap_or(500), raised.message)
}

fn raised_status(status: u16, message: String) -> OperationError {
    OperationError::Provider {
        response: Box::new(UpstreamResponse {
            status,
            headers: HeaderMap::new(),
            body: message.into_bytes(),
        }),
    }
}
