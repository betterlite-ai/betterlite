use crate::routing::router_core::strategy_state::loggers::selectors::error::UsageTtlError;
use crate::server::chat_setup::provider_call::CallError;
use betterlite_core::operation::chat::ChatFailure;
use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::tls::TlsPolicyError;
use betterlite_env::EnvError;
use betterlite_error::dispatch::{DispatchInput, RawException, RawExceptionBody, dispatch};
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_error::error::ErrorClass;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_http::error::{FailureMapping, ProviderFailure};
use betterlite_http::proxy::pool::PoolError;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::DeploymentError;
use betterlite_openai::chat::execution::ChatError;
use betterlite_provider::anthropic_dispatch::gateway::runtime::RuntimeError;
use betterlite_provider::regional_host_dispatch::gateway::runtime::RegionalRuntimeError;
use betterlite_provider::self_hosted_dispatch::runtime::SelfHostedRuntimeError;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::Redactor;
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
    #[error(transparent)]
    UsageTtl {
        #[from]
        source: UsageTtlError,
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

// a failed read carries no SSE frame, so the readers write the event an error frame with the same fields would map to
pub(crate) fn failure_envelope(
    failure: &ProviderFailure,
    model: &str,
    provider: &str,
    fallback: Option<&Redactor>,
) -> serde_json::Result<String> {
    let message = &failure.message;
    let envelope = match (fallback, failure.mapping) {
        (None, FailureMapping::Raw | FailureMapping::Mapped) => internal_envelope(),
        (Some(redactor), FailureMapping::Mapped) => {
            let fields = (failure.error_type.clone(), failure.param.clone());
            write_error(
                failure.status.unwrap_or(500),
                fields,
                Some(message),
                redactor,
            )
        }
        (Some(redactor), FailureMapping::Raw) => {
            let body = RawExceptionBody {
                kind: wire_text(&failure.error_type),
                param: wire_text(&failure.param),
                code: failure.code.clone(),
                message: Some(message.clone()),
                error: None,
            };
            let read = Some((failure.status, body));
            let metadata =
                classify_stream_failure(provider, model, message, read, redactor).metadata();
            write_error(
                metadata.status_code,
                (metadata.error_type, metadata.param),
                Some(message),
                redactor,
            )
        }
    };
    serde_json::to_string(&envelope)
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

// openai.APIError reads the body with .get, so an absent and a null field both reach the mapper as None
fn wire_text(field: &WireField) -> Option<String> {
    match field {
        WireField::Text(text) => Some(text.clone()),
        WireField::Missing(_) | WireField::Null => None,
    }
}

pub(crate) fn classify_stream_failure(
    provider: &str,
    model: &str,
    message: &str,
    read: Option<(Option<u16>, RawExceptionBody)>,
    redactor: &Redactor,
) -> ErrorClass {
    // a message-only error keeps its old classification, so the body only travels with a reading after content
    let (status_code, body) = read.map_or((None, None), |(code, raw_body)| (code, Some(raw_body)));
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
    dispatch(&DispatchInput::Raw(Box::new(raw)), redactor)
}

// Only the terminal SSE frame uses the provider message to apply ProxyException's routing codes.
pub(crate) fn write_error(
    status: u16,
    (error_type, param): (WireField, WireField),
    routing_message: Option<&str>,
    redactor: &Redactor,
) -> ErrorResponse {
    let (kind, parameter, code) = if let Some(text) = routing_message {
        let init = ProxyExceptionInit {
            message: text.to_owned(),
            error_type: String::new(),
            param: None,
            code: ExceptionCode::Status(i64::from(status)),
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        };
        (
            redacted(error_type, redactor),
            redacted(param, redactor),
            ProxyException::new(init).code,
        )
    } else {
        (error_type, param, status.to_string())
    };
    let error = ErrorObject {
        message: String::from(STREAM_FAILURE_MESSAGE),
        error_type: kind,
        param: parameter,
        code: WireField::Text(code),
    };
    ErrorResponse { error }
}

// A provider's own type or param can carry a credential, so it is redacted like a message.
fn redacted(field: WireField, redactor: &Redactor) -> WireField {
    match field {
        WireField::Text(text) => WireField::Text(redactor.redact_string(&text)),
        kept @ (WireField::Missing(_) | WireField::Null) => kept,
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
