use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::records::{
    MessagesNativeCallResult, MessagesNativeRequest,
};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_execute::seams::MessagesInterceptor;
use betterlite_core::api::skills::wiring::messages::MessagesDispatchService;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::{DateTime, FixedOffset, Utc};
use secrecy::ExposeSecret as _;
use serde::Serialize;
use thiserror::Error;

use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch as _, MessagesOutcome};
use crate::routes::anthropic_messages::gateway::GatewayMessagesDispatch;
use crate::state::ServerState;

pub struct MessagesDispatchAdapter {
    gateway: GatewayMessagesDispatch,
}

impl MessagesDispatchAdapter {
    #[must_use]
    pub fn new(state: &ServerState) -> Self {
        let interceptors: Arc<[Arc<dyn MessagesInterceptor>]> = Arc::from(Vec::new());
        let clock: Arc<dyn Fn() -> DateTime<FixedOffset> + Send + Sync> =
            Arc::new(|| Utc::now().fixed_offset());
        Self {
            gateway: GatewayMessagesDispatch::new(state, interceptors, clock),
        }
    }
}

#[derive(Debug, Error)]
pub enum MessagesDispatchAdapterError {
    #[error("the messages input carries no request")]
    MissingRequest,
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Gateway(#[from] Box<MessagesCallError>),
    #[error("the messages continuation cannot stream")]
    Stream,
}

impl MessagesDispatchService for MessagesDispatchAdapter {
    type Error = MessagesDispatchAdapterError;

    async fn dispatch(
        &self,
        input: MessagesDispatchInput,
    ) -> Result<MessagesNativeCallResult, MessagesDispatchAdapterError> {
        let data = request_map(&input)?;
        let outcome = self
            .gateway
            .dispatch(data)
            .await
            .map_err(|error| MessagesDispatchAdapterError::Gateway(Box::new(error)))?;
        match outcome {
            MessagesOutcome::Message { body, .. } => {
                let answer = serde_json::from_value::<Json>(JsonValue::Object(body))?;
                Ok(MessagesNativeCallResult::Native(Box::new(
                    MessagesEntryResult::Response(answer),
                )))
            }
            MessagesOutcome::Stream { .. } => Err(MessagesDispatchAdapterError::Stream),
        }
    }
}

// The gateway sanitizes messages itself, so presanitized is dropped; a client handle has no request-map key.
fn insert_request(
    data: &mut JsonMap,
    request: &MessagesNativeRequest,
) -> Result<(), serde_json::Error> {
    data.insert(String::from("model"), serde_json::to_value(&request.model)?);
    data.insert(
        String::from("messages"),
        serde_json::to_value(&request.messages)?,
    );
    data.insert(String::from("stream"), JsonValue::Bool(request.stream));
    insert_optional(data, "max_tokens", request.max_tokens.as_ref())?;
    insert_optional(data, "metadata", request.metadata.as_ref())?;
    insert_optional(data, "stop_sequences", request.stop_sequences.as_ref())?;
    insert_optional(data, "system", request.system.as_ref())?;
    insert_optional(data, "temperature", request.temperature.as_ref())?;
    insert_optional(data, "thinking", request.thinking.as_ref())?;
    insert_optional(data, "tool_choice", request.tool_choice.as_ref())?;
    insert_optional(data, "tools", request.tools.as_ref())?;
    insert_optional(data, "top_k", request.top_k.as_ref())?;
    insert_optional(data, "top_p", request.top_p.as_ref())?;
    insert_optional(data, "container", request.container.as_ref())?;
    insert_optional(data, "api_base", request.api_base.as_ref())?;
    insert_optional(
        data,
        "custom_llm_provider",
        request.custom_llm_provider.as_ref(),
    )?;
    if let Some(key) = request.api_key.as_ref() {
        data.insert(
            String::from("api_key"),
            JsonValue::String(key.expose_secret().to_owned()),
        );
    }
    Ok(())
}

pub(super) fn request_map(
    input: &MessagesDispatchInput,
) -> Result<JsonMap, MessagesDispatchAdapterError> {
    let Some(request) = input.request.as_ref() else {
        return Err(MessagesDispatchAdapterError::MissingRequest);
    };
    // The gateway reads its CallSettings from ServerState, so input.settings is not a request-map key.
    let mut data = JsonMap::with_capacity(input.forwarded.len().saturating_add(17));
    for (key, value) in &input.forwarded {
        data.insert(key.clone(), serde_json::to_value(value)?);
    }
    insert_request(&mut data, request)?;
    Ok(data)
}

fn insert_optional<T>(
    data: &mut JsonMap,
    key: &str,
    value: Option<&T>,
) -> Result<(), serde_json::Error>
where
    T: Serialize,
{
    let Some(present) = value else {
        return Ok(());
    };
    data.insert(key.to_owned(), serde_json::to_value(present)?);
    Ok(())
}
