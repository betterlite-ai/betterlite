use crate::proxy_logging::failure_ports::json::text as reported_text;
use crate::routes::completions::streaming::{chunks::Origin, frames::write_error};
use crate::server::chat_setup::provider_call::CallError;
use crate::spend::failure::metadata::as_object;
use betterlite_core::operation::chat::ChatFailure;
use std::sync::Arc;

use betterlite_config::tls::TlsPolicyError;
use betterlite_env::EnvError;
use betterlite_error::dispatch::{
    DispatchInput, RawException, RawExceptionBody, RawExceptionBodyDetail, RawExceptionInnerError,
    dispatch,
};
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_error::error::ErrorClass;
use betterlite_http::error::{FailureMapping, ProviderFailure};
use betterlite_http::proxy::pool::PoolError;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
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
    started: bool,
) -> ErrorResponse {
    let message = reported_message(reported);
    // A first-frame error keeps its message-only classification and plain status code.
    let object = as_object(reported).filter(|_| started);
    let detail = object
        .and_then(|fields| fields.get("error"))
        .and_then(as_object);
    let read = object.map(|fields| event_failure(fields, detail, &message));
    let class = classified(provider, model, &message, read, redactor);
    let policy_message = if matches!(provider, "azure" | "azure_text")
        && matches!(class, ErrorClass::ContentPolicyViolation(_))
    {
        detail
            .and_then(|fields| reported_text(fields.get("message")))
            .filter(|text| !text.is_empty())
    } else {
        None
    };
    let metadata = class.metadata();
    write_error(
        metadata.status_code,
        (metadata.error_type, metadata.param),
        started.then_some(policy_message.as_deref().unwrap_or(&message)),
        redactor,
    )
}

fn event_failure(
    fields: &JsonObject,
    detail: Option<&JsonObject>,
    message: &str,
) -> (Option<u16>, RawExceptionBody) {
    let status = ["status_code", "code"]
        .into_iter()
        .find_map(|key| fields.get(key).and_then(reported_status));
    let body = RawExceptionBody {
        kind: reported_text(fields.get("type")),
        param: reported_text(fields.get("param")),
        code: reported_text(fields.get("code")),
        message: Some(message.to_owned()),
        error: detail.map(error_detail),
    };
    (status, body)
}

fn error_detail(fields: &JsonObject) -> RawExceptionBodyDetail {
    // Azure can send a numeric code alongside a valid type and policy marker.
    let text = |key| reported_text(fields.get(key));
    let inner = |key| {
        fields
            .get(key)
            .and_then(as_object)
            .map(|object| RawExceptionInnerError {
                code: reported_text(object.get("code")),
            })
    };
    RawExceptionBodyDetail {
        kind: text("type"),
        param: text("param"),
        code: text("code"),
        message: text("message"),
        inner_error: inner("inner_error"),
        innererror: inner("innererror"),
    }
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
            let metadata = classified(provider, model, message, read, redactor).metadata();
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

fn classified(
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

fn reported_message(reported: &Json) -> String {
    match reported {
        Json::Object(fields) => reported_text(fields.get("message")).unwrap_or_default(),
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
