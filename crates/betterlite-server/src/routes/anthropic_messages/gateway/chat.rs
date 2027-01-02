use std::sync::{Arc, PoisonError};
use std::time::Duration;

use super::bridge::logging::ChatLog;
use super::chunk_source::GatewayChunkSource;
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::ChatTarget;
use crate::app::inference::success_logging::chat_reply;
use crate::routes::chat::provider_fields::provider_body;
use crate::routes::chat::streaming::ChatCalls;
use crate::routing::router_weights::strip_untrusted_root_controls;
use async_trait::async_trait;
use betterlite_core::api::messages_chat_call::records::CompletionArguments;
use betterlite_core::api::messages_chat_call::seams::ChatCompletion;
use betterlite_core::api::messages_chat_output::records::ResponseRecord;
use betterlite_core::operation::chat::{ChatCall as _, ChatCallInput, ChatFailure};
use betterlite_http::error::StreamReadError;
use betterlite_models::decisions::Json as RoutedJson;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::{ChatRequest, RequestError, deployment::ChatDeployment};
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_router::deployment_identity::spec::DEFAULT_FLAGS;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::CallError;
use futures_util::stream::BoxStream;
use secrecy::SecretString;
use thiserror::Error;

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
    #[error("the chat call's fields do not convert: {0}")]
    Convert(#[source] CallError),
    #[error("no model_list entry serves {model}")]
    NotFound { model: String },
    #[error("the chat call's deployment did not resolve: {0}")]
    Deployment(#[source] CallError),
    #[error("the chat call returned an answer of the other kind")]
    Mode,
    #[error(transparent)]
    Failure(#[from] ChatFailure),
    #[error("the provider answer is not a chat completion: {0}")]
    Decode(#[source] serde_json::Error),
}
pub(crate) struct GatewayChatCompletion {
    pub(super) calls: Arc<ChatCalls>,
    pub(super) target: Arc<ChatTarget>,
    pub(super) context: Option<ChatCallContext>,
}

pub(super) struct ChatCallContext {
    pub(super) api_key: Option<SecretString>,
    pub(super) logging: Option<ChatLog>,
}

enum CallMode {
    Complete,
    Stream,
}
enum Exchange {
    Complete(Vec<u8>),
    Stream(BoxStream<'static, Result<Vec<u8>, StreamReadError>>),
}
struct ChatOverrides {
    api_base: Option<String>,
    timeout: Option<Duration>,
}
impl GatewayChatCompletion {
    fn deployment(
        &self,
        arguments: &CompletionArguments,
        overrides: ChatOverrides,
    ) -> Result<ChatDeployment, GatewayChatError> {
        let mut routed: RequestMap = converted(&arguments.fields)
            .map_err(|class| GatewayChatError::Convert(CallError::from(class)))?;
        routed_model_info(&mut routed);
        let mut deployment = self
            .target
            .pick(&routed)
            .map_err(GatewayChatError::Deployment)?;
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
        Ok(deployment)
    }

    async fn exchange(
        &self,
        arguments: &CompletionArguments,
        mode: CallMode,
    ) -> Result<(ChatRequest, Exchange), GatewayChatError> {
        let (request, overrides) = chat_request(&arguments.fields)?;
        // the bridge always names a model; a call without one has nothing to route
        if request.model.is_none() {
            return Err(GatewayChatError::NotFound {
                model: String::new(),
            });
        }
        let deployment = self.deployment(arguments, overrides)?;
        let control = self.calls.prepare(&request)?;
        let input = ChatCallInput {
            deployment,
            request: &request,
            logging: self
                .context
                .as_ref()
                .and_then(|context| context.logging.as_ref())
                .map(|log| log.state.as_ref()),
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
        if let Some(log) = self
            .context
            .as_ref()
            .and_then(|context| context.logging.as_ref())
            && let Some(exit) = &log.exit
        {
            let reply =
                chat_reply(&body, exit.handler.clock.now()).map_err(GatewayChatError::Decode)?;
            *log.reply.lock().unwrap_or_else(PoisonError::into_inner) = Some(reply);
        }
        Ok(record)
    }
    async fn stream(&self, arguments: &CompletionArguments) -> Result<Self::Source, Self::Error> {
        let (request, exchange) = self.exchange(arguments, CallMode::Stream).await?;
        let Exchange::Stream(body) = exchange else {
            return Err(GatewayChatError::Mode);
        };
        let logging = self
            .context
            .as_ref()
            .and_then(|context| context.logging.as_ref());
        Ok(GatewayChunkSource::new(
            &arguments.fields,
            &request,
            body,
            logging,
        ))
    }
}

fn chat_request(fields: &Object) -> Result<(ChatRequest, ChatOverrides), GatewayChatError> {
    let mut kept = fields.clone();
    let timeout = take_timeout(&mut kept)?;
    let api_base = take_text(&mut kept, "api_base")?;
    kept.shift_remove("context_management");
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
    if let Some(name) = REFUSED_KEYS.iter().find(|name| kept.contains_key(**name)) {
        return Err(GatewayChatError::Request(RequestError::Unsupported {
            name: (*name).to_owned(),
        }));
    }
    // The bridge has already translated the model and messages, so both come from the same call.
    let data = serde_json::to_value(kept)
        .and_then(serde_json::from_value)
        .map_err(GatewayChatError::Encode)?;
    let body = provider_body(&data, &data, []);
    let bytes = serde_json::to_vec(&body).map_err(GatewayChatError::Encode)?;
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

// the router's anthropic_messages call names its row in litellm_metadata.model_info.id, which wins over the caller's top-level model_info
fn routed_model_info(request: &mut RequestMap) {
    let Some(RoutedJson::Object(metadata)) = request.get("litellm_metadata") else {
        return;
    };
    let Some(RoutedJson::Object(info)) = metadata.get("model_info") else {
        return;
    };
    let Some(RoutedJson::Text(routed_id)) = info.get("id").cloned() else {
        return;
    };
    let slot = request
        .entry("model_info".to_owned())
        .or_insert(RoutedJson::Null);
    match slot {
        RoutedJson::Object(fields) => {
            fields.insert("id".to_owned(), RoutedJson::Text(routed_id));
        }
        RoutedJson::Null
        | RoutedJson::Bool(_)
        | RoutedJson::Number(_)
        | RoutedJson::Text(_)
        | RoutedJson::List(_) => {
            let fields = JsonObject::from([("id".to_owned(), RoutedJson::Text(routed_id))]);
            *slot = RoutedJson::Object(fields);
        }
    }
}
