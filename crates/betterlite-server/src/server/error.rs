use crate::server::chat_setup::provider_call::CallError;
use betterlite_core::operation::chat::ChatFailure;
use std::sync::Arc;

use betterlite_config::tls::TlsPolicyError;
use betterlite_config::types::RoutingStrategy;
use betterlite_env::EnvError;
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_error::error::class_message;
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

pub(crate) fn chat_failure(error: CallError<ChatError>) -> ChatFailure {
    match error {
        CallError::Route(route) => ChatFailure::Route(route),
        CallError::Operation { source } => ChatFailure::Internal {
            message: source.to_string(),
        },
        CallError::Mismatched => ChatFailure::Mismatched,
    }
}

// LiteLLM's mid-stream handler maps the failure through exception_type before it writes ProxyException's fields.
// The reported message only feeds classification; the client reads the mapped exception's own message.
pub(crate) fn stream_error_envelope(
    provider: &str,
    model: &str,
    reported: &Json,
    redactor: &Redactor,
) -> ErrorResponse {
    let message = reported_message(reported);
    let raw = RawException {
        model: model.to_owned(),
        custom_llm_provider: provider.to_owned(),
        error_str: message.clone(),
        status_code: None,
        status_code_is_synthesized: false,
        message: Some(message),
        body: None,
        exception_type: String::new(),
    };
    let class = dispatch(&DispatchInput::Raw(Box::new(raw)), redactor);
    let metadata = class.metadata();
    let error = ErrorObject {
        message: class_message(&class),
        error_type: metadata.error_type,
        param: metadata.param,
        code: WireField::Text(metadata.status_code.to_string()),
    };
    ErrorResponse { error }
}

// extract_error_from_chunk reads error.message; an object without one contributes no text the dispatcher could echo.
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

// The redactor's patterns are static, so its construction only fails on a build defect; the fixed text keeps the frame safe.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn internal_envelope() -> ErrorResponse {
    let error = ErrorObject {
        message: String::from("the provider failed while streaming"),
        error_type: WireField::Null,
        param: WireField::Null,
        code: WireField::Text(String::from("500")),
    };
    ErrorResponse { error }
}
