use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::records::{
    MessagesNativeCallResult, MessagesNativeRequest,
};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::skills::wiring::messages::MessagesDispatchService;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use secrecy::ExposeSecret as _;
use serde::Serialize;
use thiserror::Error;

use super::advisor::AdvisorPorts;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::MessagesOutcome;

pub struct MessagesDispatchAdapter {
    pub(super) ports: Arc<AdvisorPorts>,
}

impl MessagesDispatchAdapter {
    fn check_transport_conflicts(
        &self,
        data: &JsonMap,
    ) -> Result<(), MessagesDispatchAdapterError> {
        let Some(routing) = self.ports.routing.as_deref() else {
            return Ok(());
        };
        let model = data
            .get("model")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let recognized =
            routing.model_names.contains(model) || routing.deployment_by_id(model).is_some();
        let specific_deployment = if recognized {
            false
        } else if is_provider_qualified(model) {
            return Ok(());
        } else if routing.patterns.route(model, None).is_some() {
            false
        } else if routing.deployment_names.contains(model) {
            true
        } else {
            return Ok(());
        };
        let fields = self
            .ports
            .transport_conflicts(data, model, specific_deployment);
        if fields.is_empty() {
            return Ok(());
        }
        Err(MessagesDispatchAdapterError::TransportConflict { fields })
    }

    async fn dispatch_routed(&self, data: JsonMap) -> Result<MessagesOutcome, MessagesCallError> {
        let Some(routing) = self.ports.routing.as_deref() else {
            return self.ports.dispatch.dispatch(data).await;
        };
        let model = data
            .get("model")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        if routing.model_names.contains(model) || routing.deployment_by_id(model).is_some() {
            return routing.anthropic_messages(data, false).await;
        }
        if is_provider_qualified(model) {
            return self.ports.dispatch.dispatch(data).await;
        }
        if routing.patterns.route(model, None).is_some() {
            return routing.anthropic_messages(data, false).await;
        }
        if routing.deployment_names.contains(model) {
            return routing.anthropic_messages(data, true).await;
        }
        self.ports.dispatch.dispatch(data).await
    }
}

// The hook calls the SDK directly, so a provider-qualified model resolves its own provider credentials.
fn is_provider_qualified(model: &str) -> bool {
    model
        .split_once('/')
        .is_some_and(|(provider, name)| !provider.is_empty() && !name.is_empty())
}

#[derive(Debug, Error)]
pub enum MessagesDispatchAdapterError {
    #[error("the messages input carries no request")]
    MissingRequest,
    #[error("the messages request field {field} conflicts with the forwarded request map")]
    DuplicateField { field: String },
    #[error("the messages request field client cannot be sent through the gateway request map")]
    UnsupportedClient,
    #[error(
        "the messages request transport fields {} conflict with the routed deployment",
        .fields.join(", ")
    )]
    TransportConflict { fields: Vec<&'static str> },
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
        self.check_transport_conflicts(&data)?;
        let outcome = self
            .dispatch_routed(data)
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
    if request.client.is_some() {
        return Err(MessagesDispatchAdapterError::UnsupportedClient);
    }
    // The gateway reads its CallSettings from ServerState, so input.settings is not a request-map key.
    let mut typed = JsonMap::with_capacity(17);
    insert_request(&mut typed, request)?;
    let mut data = JsonMap::with_capacity(input.forwarded.len().saturating_add(typed.len()));
    for (key, value) in &input.forwarded {
        data.insert(key.clone(), serde_json::to_value(value)?);
    }
    for (key, value) in typed {
        if data.contains_key(&key) {
            return Err(MessagesDispatchAdapterError::DuplicateField { field: key });
        }
        data.insert(key, value);
    }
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
