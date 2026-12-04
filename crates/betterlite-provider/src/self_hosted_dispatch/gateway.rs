use std::io::Error as IoError;

use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_logging::logging_pre_post::env::PrePostEnv;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_prompts::arguments::json::{Json, Object};
use chrono::Utc;
use http::HeaderMap;
use http::header::AUTHORIZATION;
use serde_json::Error as JsonError;
use uuid::Uuid;

use crate::anthropic_dispatch::gateway::logging::{TracingSink, state};
use crate::operation::{OperationError, OperationRequest, OperationResult, RequestKind};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedKind, PreparedRequest, Upstream};
use crate::self_hosted_dispatch::native;
use crate::self_hosted_dispatch::SelfHosted;
use crate::self_hosted_dispatch::SelfHostedPrepared;
use crate::self_hosted_dispatch::call::EmbeddingCall;
use crate::self_hosted_dispatch::error::DispatchError;
use crate::self_hosted_dispatch::runtime::SelfHostedRuntime;

pub(super) mod chat;
pub(super) mod embedding;
pub(super) mod params;
mod reply;
mod tests;

// The text route's bridge names this passthrough key, so the stream usage policy can tell /v1/completions from the chat route.
pub const TEXT_COMPLETION_ROUTE: &str = "text_completion_route";

// The shared embedding's ready values: execute runs the arm's dispatch over them and sends the result.
#[derive(Debug, Clone)]
pub struct SharedCall {
    pub(super) member: SelfHosted,
    pub(super) call: EmbeddingCall,
}

pub(super) fn prepare(
    member: SelfHosted,
    request: &OperationRequest,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
) -> Result<PreparedRequest, OperationError> {
    let runtime = runtime_for(member, deployment)?;
    match request.kind() {
        RequestKind::Chat(operation) => {
            if member.is_native() {
                native::prepare_chat(member, operation, deployment, catalog, runtime, false)
            } else {
                chat::prepare(
                    &chat::ChatPrepare {
                        member,
                        deployment,
                        catalog,
                        runtime,
                        stream: false,
                    },
                    operation,
                )
            }
        }
        RequestKind::Stream(operation) => {
            if member.is_native() {
                native::prepare_chat(member, operation, deployment, catalog, runtime, true)
            } else {
                let prepared = chat::prepare(
                    &chat::ChatPrepare {
                        member,
                        deployment,
                        catalog,
                        runtime,
                        stream: true,
                    },
                    operation,
                )?;
                // the Oobabooga stream keeps B10233's request and has its raw lines read as native frames
                if member == SelfHosted::Oobabooga {
                    native::oobabooga_stream(prepared, operation, deployment)
                } else {
                    Ok(prepared)
                }
            }
        }
        RequestKind::Embedding(operation) => {
            if matches!(member, SelfHosted::Ollama | SelfHosted::Triton) {
                native::prepare_embedding(member, operation, deployment, runtime)
            } else {
                embedding::prepare(member, operation, deployment, runtime)
            }
        }
        RequestKind::Other => Err(unavailable(member)),
    }
}

// The one mapping a raised arm failure and the shared embedding's error use.
pub(super) fn dispatch_error(error: DispatchError) -> OperationError {
    match error {
        DispatchError::Encode { source } => OperationError::Encode { source },
        other @ (DispatchError::Vllm(_)
        | DispatchError::Petals(_)
        | DispatchError::Handler(_)
        | DispatchError::Lemonade(_)
        | DispatchError::MissingTritonApiBase
        | DispatchError::MissingApiBase { .. }
        | DispatchError::OllamaEmbeddingInput
        | DispatchError::StreamFlag) => raised(other.status(), other.to_string()),
    }
}

pub(super) async fn execute(
    client: &ProxiedClient,
    prepared: &PreparedRequest,
    deployment: &Deployment,
) -> Result<Upstream, OperationError> {
    if let PreparedRequest::SelfHosted(inner) = prepared {
        return match inner {
            SelfHostedPrepared::Shared(call) => {
                embedding::execute(call, client, deployment).await
            }
            SelfHostedPrepared::Native(call) => native::execute(call, client, deployment).await,
        };
    }
    prepared.send(client).await
}

pub(super) fn decode(
    member: SelfHosted,
    prepared: &PreparedRequest,
    upstream: Upstream,
) -> Result<OperationResult, OperationError> {
    if let PreparedRequest::SelfHosted(inner) = prepared {
        return match inner {
            SelfHostedPrepared::Shared(call) => embedding::decode_shared(call, upstream),
            SelfHostedPrepared::Native(call) => native::decode(call, upstream),
        };
    }
    match prepared.kind() {
        PreparedKind::Embedding(_) => embedding::decode(member, prepared, upstream),
        PreparedKind::Chat(_) | PreparedKind::Stream(_) => {
            reply::decode(member, prepared, upstream)
        }
        PreparedKind::Other => Err(failure(String::from(
            "the self-hosted adapter was given another prepared request",
        ))),
    }
}

// The runtime every member reads; the native members need the counter and the fetch policy it carries.
pub(super) fn runtime_for(
    member: SelfHosted,
    deployment: &Deployment,
) -> Result<&SelfHostedRuntime, OperationError> {
    deployment
        .self_hosted
        .as_deref()
        .ok_or_else(|| unavailable(member))
}

// The client's own model name, which the proxy writes over the routed reply's model.
pub(super) fn client_model(prepared: &PreparedRequest) -> Option<&str> {
    match prepared.kind() {
        PreparedKind::Chat(chat) | PreparedKind::Stream(chat) | PreparedKind::Embedding(chat) => {
            chat.client_model.as_deref()
        }
        PreparedKind::Other => None,
    }
}

// The logging state hosted_vllm's post-call log writes through, built as the Anthropic gateway builds its own.
pub(super) fn call_logging<'runtime>(
    runtime: &'runtime SelfHostedRuntime,
    model: &str,
) -> Result<(LoggingState, PrePostEnv<'runtime>), OperationError> {
    let call_id = Uuid::new_v4().to_string();
    state(
        &TracingSink,
        &runtime.redactor,
        model,
        &call_id,
        Utc::now().fixed_offset(),
    )
    .map_err(|source| raised(None, source.to_string()))
}

// A prepared request derives Debug, so every credential header must print the name and nothing else.
pub(super) fn sensitive_credentials(mut headers: HeaderMap) -> HeaderMap {
    for (name, value) in &mut headers {
        if *name == AUTHORIZATION {
            value.set_sensitive(true);
        }
    }
    headers
}

// The OpenAI client merges extra_body into the request body last, so its keys land at the top level.
pub(super) fn flatten_extra(body: &mut Object) -> Result<(), OperationError> {
    let Some(extra) = body.shift_remove("extra_body") else {
        return Ok(());
    };
    let Json::Object(entries) = extra else {
        return Err(failure(String::from(
            "the extra_body parameter is not an object",
        )));
    };
    for (name, value) in entries {
        body.insert(name, value);
    }
    Ok(())
}

pub(super) fn unavailable(member: SelfHosted) -> OperationError {
    OperationError::UnavailableAdapter {
        provider: member.slug().to_owned(),
    }
}

// A failure LiteLLM raises as a 500 before or after the call, kept in the encode variant OperationError has.
pub(super) fn failure(message: String) -> OperationError {
    OperationError::Encode {
        source: JsonError::io(IoError::other(message)),
    }
}

// The one mapping a raised arm failure, a logging failure and a shared embedding error share.
pub(super) fn raised(status: Option<u16>, message: String) -> OperationError {
    OperationError::Provider {
        response: Box::new(UpstreamResponse {
            status: status.unwrap_or(500),
            headers: HeaderMap::new(),
            body: message.into_bytes(),
        }),
    }
}

// A missing base fails before anything is sent, with the status LiteLLM's exception carries.
pub(super) fn missing_base(member: SelfHosted) -> OperationError {
    let error = DispatchError::MissingApiBase {
        provider: member.slug().to_owned(),
    };
    raised(error.status(), error.to_string())
}
