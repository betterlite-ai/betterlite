use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::messages_native_call::records::{
    IS_ASYNC_KEY, MessagesNativeCallInput, MessagesNativeRequest,
};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::hooks::{
    failure_deployment_hook, pre_call_deployment_hook, success_deployment_hook,
};
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_generic::ports::{MessagesCall, MessagesCallAnswer};

use super::SdkHooks;
use super::messages::CALL_TYPE;
use crate::app::inference::google_sdk_call::converted;
use crate::proxy_logging::state::ProxyLogging;
use crate::state::sdk_callbacks::Slot;

// the arguments anthropic_messages declares, in the order its kwargs list them; every other key is a forwarded extra
const DECLARED: [&str; 16] = [
    "model",
    "messages",
    "max_tokens",
    "metadata",
    "stop_sequences",
    "stream",
    "system",
    "temperature",
    "thinking",
    "tool_choice",
    "tools",
    "top_k",
    "top_p",
    "container",
    "api_base",
    "custom_llm_provider",
];

// litellm.anthropic_messages' wrapper on a routed attempt; the router's one dispatcher gets no per-request handle, so it reads the list per attempt
pub struct HookedMessagesCall {
    pub inner: Arc<dyn MessagesCall>,
    pub callbacks: Slot,
    pub logging: Arc<ProxyLogging>,
}

#[async_trait]
impl MessagesCall for HookedMessagesCall {
    async fn call(&self, input: MessagesNativeCallInput) -> Result<MessagesCallAnswer, ErrorClass> {
        let hooks = SdkHooks::snapshot(&self.callbacks, &self.logging)
            .map_err(|error| plain_error(&error.to_string()))?;
        // with no hooks the attempt sends the router's input as it came
        if hooks.deployment.is_empty() {
            return self.inner.call(input).await;
        }
        let hooked = pre_call_deployment_hook(&hooks.deployment, &hook_kwargs(&input)?, CALL_TYPE)
            .await
            .map_err(|error| plain_error(&error.to_string()))?;
        let sent = self.inner.call(rebuilt(input, hooked.clone())?).await;
        settled(&hooks, &hooked, sent).await
    }
}

// the kwargs the wrapper hands its hooks: the forwarded extras, then every declared argument that is set; the key and the client stay out
fn hook_kwargs(input: &MessagesNativeCallInput) -> Result<RequestMap, ErrorClass> {
    let request = &input.request;
    let values: [Json; 16] = [
        converted(&request.model)?,
        converted(&request.messages)?,
        converted(request.max_tokens)?,
        converted(&request.metadata)?,
        converted(&request.stop_sequences)?,
        Json::Bool(request.stream),
        converted(&request.system)?,
        converted(request.temperature)?,
        converted(&request.thinking)?,
        converted(&request.tool_choice)?,
        converted(&request.tools)?,
        converted(request.top_k)?,
        converted(request.top_p)?,
        converted(&request.container)?,
        converted(&request.api_base)?,
        converted(&request.custom_llm_provider)?,
    ];
    let mut kwargs = input.forwarded.clone();
    kwargs.shift_remove(IS_ASYNC_KEY);
    for (name, value) in DECLARED.into_iter().zip(values) {
        if !matches!(value, Json::Null) {
            kwargs.insert(name.to_owned(), value);
        }
    }
    Ok(kwargs)
}

// the attempt sends what the hooks left, with its own key, client, settings, sanitize marker and async marker
fn rebuilt(
    input: MessagesNativeCallInput,
    mut hooked: RequestMap,
) -> Result<MessagesNativeCallInput, ErrorClass> {
    let mut declared = RequestMap::new();
    for name in DECLARED {
        if let Some(value) = hooked.shift_remove(name) {
            declared.insert(name.to_owned(), value);
        }
    }
    let mut request: MessagesNativeRequest = converted(declared)?;
    request.api_key = input.request.api_key;
    request.client = input.request.client;
    request.presanitized = input.request.presanitized;
    if let Some(marker) = input.forwarded.get(IS_ASYNC_KEY) {
        hooked.insert(IS_ASYNC_KEY.to_owned(), marker.clone());
    }
    Ok(MessagesNativeCallInput {
        request,
        settings: input.settings,
        forwarded: hooked,
    })
}

// the wrapper's exits: a failed send runs the failure hooks and keeps its own error, a complete message runs the success hooks
async fn settled(
    hooks: &SdkHooks,
    request: &RequestMap,
    sent: Result<MessagesCallAnswer, ErrorClass>,
) -> Result<MessagesCallAnswer, ErrorClass> {
    match sent {
        Err(class) => {
            failure_deployment_hook(&hooks.deployment, request, &class, CALL_TYPE).await;
            Err(class)
        }
        Ok(MessagesCallAnswer {
            answer: MessagesEntryResult::Response(body),
            source,
        }) => {
            let answered = success_deployment_hook(&hooks.deployment, request, &body, CALL_TYPE)
                .await
                .map_err(|error| plain_error(&error.to_string()))?;
            Ok(MessagesCallAnswer {
                answer: MessagesEntryResult::Response(answered),
                source,
            })
        }
        // the wrapper returns a stream before its success hook runs
        Ok(
            kept @ MessagesCallAnswer {
                answer: MessagesEntryResult::Stream(_) | MessagesEntryResult::None,
                ..
            },
        ) => Ok(kept),
    }
}
