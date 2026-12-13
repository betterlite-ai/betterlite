use crate::server::chat_setup::provider_call::CallError;
use betterlite_core::operation::chat::ChatFailure;
use std::sync::Arc;

use crate::routes::chat::{CallContext, streaming::failure_headers};
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse as _, Response},
};
use betterlite_config::tls::TlsPolicyError;
use betterlite_config::types::RoutingStrategy;
use betterlite_env::EnvError;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_http::proxy::pool::PoolError;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::deployment::DeploymentError;
use betterlite_openai::chat::execution::ChatError;
use betterlite_provider::anthropic_dispatch::gateway::runtime::RuntimeError;
use betterlite_provider::regional_host_dispatch::gateway::runtime::RegionalRuntimeError;
use betterlite_provider::self_hosted_dispatch::runtime::SelfHostedRuntimeError;
use betterlite_redact::error::RedactionError;
use betterlite_tokenizer::count::error::CountError;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use thiserror::Error;
use url::ParseError;

#[derive(Debug, Error)]
pub enum ChatCallsError {
    #[error("the token counter limits are invalid: {source}")]
    Counter {
        #[from]
        source: CountError,
    },
    #[error("the Anthropic runtime could not be built: {source}")]
    Runtime {
        #[from]
        source: Arc<RuntimeError>,
    },
    #[error("the regional host runtime could not be built: {source}")]
    Regional {
        #[from]
        source: Arc<RegionalRuntimeError>,
    },
    #[error("the self-hosted runtime could not be built: {source}")]
    SelfHosted {
        #[from]
        source: Arc<SelfHostedRuntimeError>,
    },
}

#[derive(Debug, Error)]
pub enum ChatSetupError {
    #[error(transparent)]
    Environment {
        #[from]
        source: EnvError,
    },
    #[error(transparent)]
    Deployment {
        #[from]
        source: DeploymentError,
    },
    #[error(transparent)]
    Tls {
        #[from]
        source: TlsPolicyError,
    },
    #[error(
        "model_list entry {model_name} has an api_base the aiohttp_openai provider cannot use: {source}"
    )]
    AiohttpBase {
        model_name: String,
        #[source]
        source: ParseError,
    },
    #[error(
        "model_list entry {model_name} has an api_base the anthropic provider cannot use: {source}"
    )]
    AnthropicBase {
        model_name: String,
        #[source]
        source: ParseError,
    },
    #[error(
        "model_list entry {model_name} sets no {field}: LiteLLM's global key and base chain for {provider} is not built yet"
    )]
    UnbuiltChain {
        model_name: String,
        provider: &'static str,
        field: &'static str,
    },
    #[error(
        "router_settings.routing_strategy {strategy:?} is not supported, only simple-shuffle is"
    )]
    RoutingStrategy { strategy: RoutingStrategy },
    #[error("cannot build the outbound HTTP client: {source}")]
    Client {
        #[from]
        source: PoolError,
    },
    #[error(transparent)]
    Redactor {
        #[from]
        source: RedactionError,
    },
}

// ChatError carries the first frame across dispatch in its provider response body.
#[derive(Serialize, Deserialize)]
pub(crate) struct FirstEvent<T> {
    pub(crate) upstream_time: Duration,
    pub(crate) error: T,
}

#[derive(Deserialize)]
struct Classification {
    #[serde(rename = "type")]
    kind: Option<String>,
}

pub(super) fn initial_failure(
    error: &ChatError,
    call: &CallContext<'_>,
    deployment: Option<&ChatDeployment>,
) -> Option<Response> {
    let ChatError::Provider { response } = error else {
        return None;
    };
    let picked = deployment?;
    let event: FirstEvent<Classification> = serde_json::from_slice(&response.body).ok()?;
    let status = StatusCode::from_u16(response.status).ok()?;
    let headers = failure_headers(&response.headers, picked, call, event.upstream_time);
    let body = projected_error(status.as_u16(), event.error.kind);
    Some((status, headers, Json(body)).into_response())
}

pub(crate) fn projected_error(status: u16, kind: Option<String>) -> ErrorResponse {
    let safe =
        kind.filter(|name| matches!(name.as_str(), "throttling_error" | "internal_server_error"));
    ErrorResponse {
        error: ErrorObject {
            message: "the provider failed while streaming".to_owned(),
            error_type: safe.map_or(WireField::Null, WireField::Text),
            param: WireField::Null,
            code: WireField::Text(status.to_string()),
        },
    }
}

pub(crate) fn chat_failure(error: CallError<ChatError>) -> ChatFailure {
    match error {
        CallError::Route(route) => ChatFailure::Route(route),
        CallError::Operation { source } => ChatFailure::Internal {
            message: source.to_string(),
        },
        CallError::Mismatched => ChatFailure::Mismatched,
    }
}
