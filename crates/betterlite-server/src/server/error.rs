use crate::routes::completions::streaming::chunks::Origin;
use crate::server::chat_setup::provider_call::CallError;
use betterlite_core::operation::chat::ChatFailure;
use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::tls::TlsPolicyError;
use betterlite_env::EnvError;
use betterlite_error::dispatch::{DispatchInput, RawException, RawExceptionBody, dispatch};
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_http::error::{FailureMapping, ProviderFailure};
use betterlite_http::proxy::pool::PoolError;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::DeploymentError;
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::text_completion_transport::error::{ErrorStatus, TextCompletionError};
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

// an event before any content keeps its message-only class, so a first-frame error still answers as plain JSON with that status
pub(crate) fn stream_error_envelope(
    provider: &str,
    model: &str,
    reported: &Json,
    redactor: &Redactor,
    started: bool,
) -> ErrorResponse {
    let message = reported_message(reported);
    let (Json::Object(fields), true) = (reported, started) else {
        return classified(provider, model, &message, (None, None), redactor);
    };
    // an explicit status_code outranks the code, and a symbolic code leaves the body to the mapper on its own
    let status = fields
        .get("status_code")
        .and_then(reported_status)
        .or_else(|| fields.get("code").and_then(reported_status));
    let body = RawExceptionBody {
        kind: reported_text(fields.get("type")),
        param: reported_text(fields.get("param")),
        code: None,
        message: Some(message.clone()),
        error: None,
    };
    classified(provider, model, &message, (status, Some(body)), redactor)
}

// a failed read carries no SSE frame, so the readers write the event an error frame with the same fields would map to
pub(crate) fn failure_envelope(
    failure: &ProviderFailure,
    model: &str,
    origin: &Origin,
    fallback: Option<&Redactor>,
) -> serde_json::Result<String> {
    let provider = match origin {
        Origin::Provider(provider) => provider.slug.as_str(),
        Origin::Bedrock => "bedrock",
    };
    let message = &failure.message;
    let envelope = match (fallback, failure.mapping) {
        (None, FailureMapping::Raw | FailureMapping::Mapped) => internal_envelope(),
        (Some(redactor), FailureMapping::Mapped) => {
            let fields = (failure.error_type.clone(), failure.param.clone());
            written(failure.status, fields, message, redactor)
        }
        (Some(redactor), FailureMapping::Raw) => {
            let body = RawExceptionBody {
                kind: wire_text(&failure.error_type),
                param: wire_text(&failure.param),
                code: None,
                message: Some(message.clone()),
                error: None,
            };
            let reported = (Some(failure.status), Some(body));
            classified(provider, model, message, reported, redactor)
        }
    };
    serde_json::to_string(&envelope)
}

// LiteLLM's OpenAIError: a text stream's failure keeps the SDK error's status, 500 when it had none, and its text
pub(crate) fn text_failure(error: &TextCompletionError) -> ProviderFailure {
    let status = match error.status {
        ErrorStatus::Code(status) => status,
        ErrorStatus::Missing | ErrorStatus::Null => 500,
    };
    ProviderFailure::raw(status, error.message.clone())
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

// openai.APIError reads the body with .get, so an absent and a null field both reach the mapper as None
fn wire_text(field: &WireField) -> Option<String> {
    match field {
        WireField::Text(text) => Some(text.clone()),
        WireField::Missing(_) | WireField::Null => None,
    }
}

fn classified(
    provider: &str,
    model: &str,
    message: &str,
    (status_code, body): (Option<u16>, Option<RawExceptionBody>),
    redactor: &Redactor,
) -> ErrorResponse {
    let raw = RawException {
        model: model.to_owned(),
        custom_llm_provider: provider.to_owned(),
        error_str: message.to_owned(),
        status_code,
        status_code_is_synthesized: false,
        message: Some(message.to_owned()),
        body,
        exception_type: String::new(),
    };
    let metadata = dispatch(&DispatchInput::Raw(Box::new(raw)), redactor).metadata();
    let fields = (metadata.error_type, metadata.param);
    written(metadata.status_code, fields, message, redactor)
}

// ProxyException sets the code from the status unless the text names no healthy deployment (429) or a tag-routing denial (401)
fn written(
    status: u16,
    (error_type, param): (WireField, WireField),
    message: &str,
    redactor: &Redactor,
) -> ErrorResponse {
    let init = ProxyExceptionInit {
        message: message.to_owned(),
        error_type: String::new(),
        param: None,
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    };
    let error = ErrorObject {
        message: String::from(STREAM_FAILURE_MESSAGE),
        error_type: redacted(error_type, redactor),
        param: redacted(param, redactor),
        code: WireField::Text(ProxyException::new(init).code),
    };
    ErrorResponse { error }
}

// a provider's own type or param can carry a credential, so it is redacted like a message
fn redacted(field: WireField, redactor: &Redactor) -> WireField {
    match field {
        WireField::Text(text) => WireField::Text(redactor.redact_string(&text)),
        kept @ (WireField::Missing(_) | WireField::Null) => kept,
    }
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
