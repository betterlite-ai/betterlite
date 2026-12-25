use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::chunk_source::GatewayChunkSource;
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::success_logging::{FullReply, SuccessExit};
use crate::routes::chat::streaming::ChatCalls;
use crate::routing::router_weights::strip_untrusted_root_controls;
use async_trait::async_trait;
use betterlite_core::api::messages_chat_call::records::CompletionArguments;
use betterlite_core::api::messages_chat_call::seams::ChatCompletion;
use betterlite_core::api::messages_chat_output::records::ResponseRecord;
use betterlite_core::operation::chat::{ChatCall as _, ChatCallInput, ChatFailure};
use betterlite_http::error::HttpError;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::chat::{ChatRequest, RequestError};
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_router::deployment_identity::spec::DEFAULT_FLAGS;
use futures_util::stream::BoxStream;
use secrecy::SecretString;
use thiserror::Error;

// acompletion's own kwargs: the deployment choice, the deadline, the provider, the proxy objects, and the router's caching flag, which the response cache step owns as on the chat route
const CALL_KEYS: [&str; 15] = [
    "caching",
    "custom_llm_provider",
    "litellm_call_id",
    "litellm_metadata",
    "context_management",
    "litellm_logging_obj",
    "litellm_router",
    "proxy_server_request",
    "user_api_key_auth",
    "is_async",
    "_litellm_messages_presanitized",
    "_skip_mcp_handler",
    "enable_tag_filtering",
    "api_base",
    "api_key",
];
// a call control the chat call cannot apply is refused by name instead of reaching the provider body
const REFUSED_KEYS: [&str; 9] = [
    "api_version",
    "base_url",
    "context_window_fallback_dict",
    "extra_headers",
    "max_retries",
    "mock_delay",
    "mock_timeout",
    "num_retries",
    "stream_timeout",
];

#[derive(Debug, Error)]
pub(crate) enum GatewayChatError {
    #[error("the chat request could not be written: {0}")]
    Encode(#[source] serde_json::Error),
    #[error(transparent)]
    Request(#[from] RequestError),
    #[error("no model_list entry serves {model}")]
    NotFound { model: String },
    #[error("the chat call returned an answer of the other kind")]
    Mode,
    #[error(transparent)]
    Failure(#[from] ChatFailure),
    #[error("the provider answer is not a chat completion: {0}")]
    Decode(#[source] serde_json::Error),
}
pub(crate) struct GatewayChatCompletion {
    pub(super) calls: Arc<ChatCalls>,
    pub(super) context: Option<ChatCallContext>,
}

pub(super) struct ChatCallContext {
    pub(super) api_key: Option<SecretString>,
    // the /v1/messages pre-call state, which an xAI failure posts on and the inner reply logs on
    pub(super) logging: Option<Arc<Mutex<LoggingState>>>,
    pub(super) exit: Option<SuccessExit>,
    // the wrapper's failure exit a broken bridged stream logs through
    pub(super) failure: Option<Arc<FailureExit>>,
    // the full reply complete() answered, logged once the handler returned
    pub(super) answered: Mutex<Option<FullReply>>,
}

enum CallMode {
    Complete,
    Stream,
}
enum Exchange {
    Complete(Vec<u8>),
    Stream(BoxStream<'static, Result<Vec<u8>, HttpError>>),
}
struct ChatOverrides {
    api_base: Option<String>,
    timeout: Option<Duration>,
}
impl GatewayChatCompletion {
    async fn exchange(
        &self,
        arguments: &CompletionArguments,
        mode: CallMode,
    ) -> Result<(ChatRequest, Exchange), GatewayChatError> {
        let (request, overrides) = chat_request(&arguments.fields)?;
        let mut deployment = pick_deployment(&self.calls.executor, &arguments.fields, &request)?;
        if let Some(api_base) = overrides.api_base
            && api_base != deployment.api_base
        {
            deployment.override_base(&api_base).map_err(|_error| {
                GatewayChatError::Request(RequestError::FieldType { name: "api_base" })
            })?;
        }
        if let Some(api_key) = self
            .context
            .as_ref()
            .and_then(|context| context.api_key.as_ref())
        {
            deployment.api_key = Some(api_key.clone());
        }
        if let Some(timeout) = overrides.timeout {
            deployment.timeout = timeout;
            deployment.timeout_seconds = timeout.as_secs_f64();
        }
        let control = self.calls.prepare(&request)?;
        let input = ChatCallInput {
            deployment,
            request: &request,
            logging: self
                .context
                .as_ref()
                .and_then(|context| context.logging.as_deref()),
        };
        let exchange = match mode {
            CallMode::Complete => {
                Exchange::Complete(self.calls.complete(input, control).await?.body)
            }
            CallMode::Stream => Exchange::Stream(self.calls.stream(input, control).await?.body),
        };
        Ok((request, exchange))
    }
}
#[async_trait]
impl ChatCompletion for GatewayChatCompletion {
    type Source = GatewayChunkSource;
    type Error = GatewayChatError;
    async fn complete(
        &self,
        arguments: &CompletionArguments,
    ) -> Result<ResponseRecord, Self::Error> {
        let (_, exchange) = self.exchange(arguments, CallMode::Complete).await?;
        let Exchange::Complete(body) = exchange else {
            return Err(GatewayChatError::Mode);
        };
        let record = serde_json::from_slice(&body).map_err(GatewayChatError::Decode)?;
        if let Some(context) = &self.context {
            context.record_reply(&body);
        }
        Ok(record)
    }
    async fn stream(&self, arguments: &CompletionArguments) -> Result<Self::Source, Self::Error> {
        let (request, exchange) = self.exchange(arguments, CallMode::Stream).await?;
        let Exchange::Stream(body) = exchange else {
            return Err(GatewayChatError::Mode);
        };
        let model = request.model.as_deref().unwrap_or_default();
        let end = self
            .context
            .as_ref()
            .and_then(|context| context.stream_end(&arguments.fields, model));
        Ok(GatewayChunkSource::new(
            &arguments.fields,
            &request,
            body,
            end,
        ))
    }
}

fn chat_request(fields: &Object) -> Result<(ChatRequest, ChatOverrides), GatewayChatError> {
    let mut kept = fields.clone();
    let timeout = take_timeout(&mut kept)?;
    let api_base = take_text(&mut kept, "api_base")?;
    kept.shift_remove("api_key");
    kept.shift_remove("metadata");
    if let Some(value) = kept.shift_remove("model_info") {
        match value {
            Json::Null => {}
            // the router hands over the deployment's whole model_info: its id picks the deployment and its default flags change no call
            Json::Object(info) => {
                if let Some(name) = info
                    .keys()
                    .find(|name| name.as_str() != "id" && !DEFAULT_FLAGS.contains(&name.as_str()))
                {
                    return Err(GatewayChatError::Request(RequestError::Unsupported {
                        name: format!("model_info.{name}"),
                    }));
                }
            }
            Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
                return Err(GatewayChatError::Request(RequestError::FieldType {
                    name: "model_info",
                }));
            }
        }
    }
    for key in CALL_KEYS {
        kept.shift_remove(key);
    }
    if let Some(name) = REFUSED_KEYS.iter().find(|name| kept.contains_key(**name)) {
        return Err(GatewayChatError::Request(RequestError::Unsupported {
            name: (*name).to_owned(),
        }));
    }
    let bytes = serde_json::to_vec(&kept).map_err(GatewayChatError::Encode)?;
    let mut request = ChatRequest::parse(&bytes).map_err(GatewayChatError::Request)?;
    strip_untrusted_root_controls(&mut request.passthrough);
    Ok((request, ChatOverrides { api_base, timeout }))
}

fn take_text(fields: &mut Object, name: &'static str) -> Result<Option<String>, GatewayChatError> {
    match fields.shift_remove(name) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(text)) => Ok(Some(text)),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(GatewayChatError::Request(RequestError::FieldType { name }))
        }
    }
}

// LiteLLM's acompletion reads timeout in seconds; the chat call applies it to the deployment it picked
fn take_timeout(fields: &mut Object) -> Result<Option<Duration>, GatewayChatError> {
    let Some(value) = fields
        .shift_remove("timeout")
        .filter(|value| !matches!(value, Json::Null))
    else {
        return Ok(None);
    };
    let Json::Number(number) = value else {
        return Err(GatewayChatError::Request(RequestError::FieldType {
            name: "timeout",
        }));
    };
    let timeout = number
        .as_f64()
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0_f64)
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .ok_or(GatewayChatError::Request(RequestError::FieldType {
            name: "timeout",
        }))?;
    Ok(Some(timeout))
}
fn pick_deployment(
    executor: &ChatExecutor,
    fields: &Object,
    request: &ChatRequest,
) -> Result<ChatDeployment, GatewayChatError> {
    if let Some(id) = model_info_id(fields)
        && let Some(deployment) = executor
            .deployments
            .iter()
            .find(|deployment| deployment.model_id == id)
    {
        return Ok(deployment.clone());
    }
    let model = request.model.as_deref().unwrap_or_default();
    executor
        .deployments
        .iter()
        .find(|deployment| deployment.litellm_model == model)
        .cloned()
        .ok_or_else(|| GatewayChatError::NotFound {
            model: model.to_owned(),
        })
}

fn model_info_id(fields: &Object) -> Option<&str> {
    let routed_id = fields
        .get("litellm_metadata")
        .and_then(|value| match value {
            Json::Object(metadata) => metadata.get("model_info"),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
        })
        .and_then(|value| match value {
            Json::Object(info) => info.get("id"),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
        });
    let direct_id = fields.get("model_info").and_then(|value| match value {
        Json::Object(info) => info.get("id"),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
    });
    let selected_id = routed_id.or(direct_id)?;
    match selected_id {
        Json::Text(value) => Some(value.as_str()),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}
