use crate::routes::completions::streaming::chunks::Origin;
use crate::server::chat_setup::provider_call::CallError;
use betterlite_core::operation::chat::ChatFailure;
use std::sync::Arc;

use betterlite_config::tls::TlsPolicyError;
use betterlite_env::EnvError;
use betterlite_error::dispatch::{DispatchInput, RawException, RawExceptionBody, dispatch};
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_http::error::ProviderFailure;
use betterlite_http::proxy::pool::PoolError;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::DeploymentError;
use betterlite_openai::chat::execution::ChatError;
use betterlite_provider::anthropic_dispatch::gateway::runtime::RuntimeError;
use betterlite_provider::regional_host_dispatch::gateway::runtime::RegionalRuntimeError;
use betterlite_provider::self_hosted_dispatch::runtime::SelfHostedRuntimeError;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::Redactor;
use betterlite_router::strategy_dispatch::error::StrategyDispatchError;
use betterlite_tokenizer::count::error::CountError;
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
    #[error(transparent)]
    RoutingStrategy {
        #[from]
        source: StrategyDispatchError,
    },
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

pub(crate) fn chat_failure(error: CallError<ChatError>) -> ChatFailure {
    match error {
        CallError::Route(route) => ChatFailure::Route(route),
        CallError::Operation { source } => ChatFailure::Internal {
            message: source.to_string(),
        },
        CallError::Mismatched => ChatFailure::Mismatched,
    }
}

// The provider's text only feeds classification; the client reads fixed gateway text under the class's own type and status.
pub(crate) const STREAM_FAILURE_MESSAGE: &str = "the provider failed while streaming";

pub(crate) fn stream_error_envelope(
    provider: &str,
    model: &str,
    reported: &Json,
    redactor: &Redactor,
) -> ErrorResponse {
    let message = reported_message(reported);
    if let Json::Object(fields) = reported
        && let Some(status) = fields.get("code").and_then(reported_status)
    {
        let failure = ProviderFailure {
            status,
            error_type: reported_text(fields.get("type")),
            param: reported_text(fields.get("param")),
            message,
        };
        return provider_envelope(provider, model, &failure, redactor);
    }
    classified(provider, model, message, None, redactor)
}

// a failed read carries no SSE frame, so the readers write the event an error frame with the same fields would map to
pub(crate) fn failure_envelope(
    failure: &ProviderFailure,
    model: &str,
    origin: &Origin,
    fallback: Option<&Redactor>,
) -> serde_json::Result<String> {
    let envelope = match (origin, fallback) {
        (Origin::Provider(provider), Some(redactor)) => {
            provider_envelope(&provider.slug, model, failure, redactor)
        }
        (Origin::Bedrock, Some(redactor)) => provider_envelope("bedrock", model, failure, redactor),
        (Origin::Provider(_) | Origin::Bedrock, None) => internal_envelope(),
    };
    serde_json::to_string(&envelope)
}

// the provider's status picks the class, and its type and param fill the fields that class reads from the body
fn provider_envelope(
    provider: &str,
    model: &str,
    failure: &ProviderFailure,
    redactor: &Redactor,
) -> ErrorResponse {
    let body = RawExceptionBody {
        kind: failure.error_type.clone(),
        param: failure.param.clone(),
        code: None,
        message: Some(failure.message.clone()),
        error: None,
    };
    let reported = Some((failure.status, body));
    classified(provider, model, failure.message.clone(), reported, redactor)
}

// a numeric or decimal-string HTTP error code is the provider's status; a symbolic or vendor code such as rate_limit_exceeded or 1302 is not
pub(crate) fn reported_status(code: &Json) -> Option<u16> {
    let status: u16 = match code {
        Json::Number(number) => number.to_string().parse().ok()?,
        Json::Text(text) => text.parse().ok()?,
        Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_) => return None,
    };
    (400..=599).contains(&status).then_some(status)
}

fn reported_text(field: Option<&Json>) -> Option<String> {
    match field {
        Some(Json::Text(text)) => Some(text.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

// a message-only error keeps its old classification, so the body only travels with a status
fn classified(
    provider: &str,
    model: &str,
    message: String,
    reported: Option<(u16, RawExceptionBody)>,
    redactor: &Redactor,
) -> ErrorResponse {
    let (status_code, body) = reported.unzip();
    let raw = RawException {
        model: model.to_owned(),
        custom_llm_provider: provider.to_owned(),
        error_str: message.clone(),
        status_code,
        status_code_is_synthesized: false,
        message: Some(message),
        body,
        exception_type: String::new(),
    };
    let class = dispatch(&DispatchInput::Raw(Box::new(raw)), redactor);
    let metadata = class.metadata();
    let error = ErrorObject {
        message: String::from(STREAM_FAILURE_MESSAGE),
        error_type: metadata.error_type,
        param: metadata.param,
        code: WireField::Text(metadata.status_code.to_string()),
    };
    ErrorResponse { error }
}

// extract_error_from_chunk reads error.message; the dispatcher classifies on it and nothing else reads it.
fn reported_message(reported: &Json) -> String {
    match reported {
        Json::Object(fields) => fields
            .get("message")
            .and_then(|message| match message {
                Json::Text(text) => Some(text.clone()),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                    None
                }
            })
            .unwrap_or_default(),
        Json::Text(text) => text.clone(),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) => {
            serde_json::to_string(reported).unwrap_or_default()
        }
    }
}

// No redactor reaches this fallback, so it carries the fixed gateway text under the generic 500 status.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn internal_envelope() -> ErrorResponse {
    let error = ErrorObject {
        message: String::from(STREAM_FAILURE_MESSAGE),
        error_type: WireField::Null,
        param: WireField::Null,
        code: WireField::Text(String::from("500")),
    };
    ErrorResponse { error }
}

mod tests;
