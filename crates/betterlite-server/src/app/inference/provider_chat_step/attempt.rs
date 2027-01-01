use std::sync::{Mutex, PoisonError};
use std::{mem, slice};

use betterlite_context::agentic_loop_plan::{FollowupMessage, JsonMap};
use betterlite_core::api::chat_response_stream_tools::fields::object;
use betterlite_models::decisions::Json;
use betterlite_models::headers::affinity::{AffinityParams, add_provider_affinity_header};
use betterlite_models::headers::provider_specific::{
    ProviderSpecificHeader, provider_specific_headers,
};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as Adapter};
use betterlite_openai::openai_base_config::{CatalogCapabilities, Headers};
use betterlite_openai::reasoning_models::{ReasoningPolicy, select_policy};
use betterlite_openai::request::HeaderEntries;
use betterlite_openai::text_completion_execution::catalog::CompletionCatalog;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::completion_options::headers::merge_request_headers;
use serde_json::value::to_raw_value;

use super::error::ProviderStepError;
use super::kwargs::provider_kwargs;
use crate::routes::chat::streaming::ChatCalls;

pub(super) struct PreparedInputs {
    pub(super) messages: Vec<FollowupMessage>,
    pub(super) params: JsonMap,
}

struct OpenAiAttempt {
    policy: ReasoningPolicy,
    headers: HeaderEntries,
    inputs: Mutex<Option<serde_json::Result<PreparedInputs>>>,
}

// The SDK prepares the model-specific parameters inside dispatch. Only a buffered provider send reaches prepare.
pub(crate) struct ProviderAttempt {
    openai: Option<OpenAiAttempt>,
    pub(super) kwargs: JsonMap,
}

impl ProviderAttempt {
    pub(crate) fn new(
        deployment: &ChatDeployment,
        request: &mut RequestMap,
        calls: &ChatCalls,
        global_timeout: Option<f64>,
    ) -> Result<Self, ProviderStepError> {
        let Adapter::OpenAi { model } = &deployment.provider else {
            return Ok(Self {
                openai: None,
                kwargs: JsonMap::new(),
            });
        };
        let headers = openai_headers(request, &calls.legacy.settings.headers)?;
        let kwargs = provider_kwargs(request, model, &deployment.api_base, global_timeout)?;
        // The gateway's SDK target uses default settings, so supply the global flag to its model mapper.
        if deployment.global_drop_params {
            request.insert("drop_params".to_owned(), Json::Bool(true));
        }
        // A nested router record is neither a provider option nor a source of callback kwargs.
        request.shift_remove("litellm_params");
        let openai = OpenAiAttempt {
            policy: model_policy(calls, model),
            headers,
            inputs: Mutex::default(),
        };
        Ok(Self {
            openai: Some(openai),
            kwargs,
        })
    }

    pub(crate) fn prepare(&self, request: &mut ChatRequest) {
        request.model = None;
        if let Some(attempt) = &self.openai {
            // The SDK filtered supported fields before this send. Reasoning models use one token limit.
            if matches!(
                attempt.policy,
                ReasoningPolicy::Gpt5Search | ReasoningPolicy::Gpt5 | ReasoningPolicy::OSeries
            ) {
                let legacy_limit = request.max_tokens.take();
                request.max_completion_tokens = request.max_completion_tokens.or(legacy_limit);
            }
            let inputs = openai_inputs(request, &attempt.headers);
            *attempt
                .inputs
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(inputs);
        }
    }

    pub(super) fn take_inputs(&self) -> serde_json::Result<Option<PreparedInputs>> {
        let Some(attempt) = &self.openai else {
            return Ok(None);
        };
        attempt
            .inputs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .transpose()
    }
}

fn model_policy(calls: &ChatCalls, model: &str) -> ReasoningPolicy {
    // ChatExecutor starts with empty model sets. O-series detection needs the live catalog entry.
    let completion = &calls.completion;
    let snapshot = completion.model_cost.load();
    let sets = completion.catalog.get(&snapshot, CompletionCatalog::grown);
    let name = model.rsplit('/').next().unwrap_or(model);
    let catalog = CatalogCapabilities {
        chat_models: sets.chat_models.get(name).cloned().into_iter().collect(),
        text_models: sets.text_models.get(name).cloned().into_iter().collect(),
    };
    select_policy(model, &catalog)
}

fn openai_inputs(
    request: &mut ChatRequest,
    headers: &HeaderEntries,
) -> serde_json::Result<PreparedInputs> {
    // OpenAI pops stream_options even when a deployment hook buffered a streaming request.
    request.stream_options = None;
    if !headers.is_empty() {
        // ChatRequest stores ordered header maps as JSON text and serializes them back as objects.
        let merged = serde_json::to_value(serde_json::to_string(headers)?)?;
        request
            .passthrough
            .insert("extra_headers".to_owned(), merged);
    }
    // SDK preparation can inject messages. Keep that exact conversation separate from the optional parameters.
    let messages = request
        .messages
        .iter()
        .map(|message| to_raw_value(message).map(FollowupMessage))
        .collect::<serde_json::Result<_>>()?;
    let original = mem::take(&mut request.messages);
    let encoded = serde_json::to_vec(request);
    request.messages = original;
    let mut params: JsonMap = serde_json::from_slice(&encoded?)?;
    params.shift_remove("messages");
    params.shift_remove("stream");
    Ok(PreparedInputs { messages, params })
}

fn openai_headers(
    request: &RequestMap,
    globals: &Headers,
) -> Result<HeaderEntries, ProviderStepError> {
    let merged = merge_request_headers(
        request.get("headers").and_then(object),
        request.get("extra_headers").and_then(object),
        &RequestMap::new(),
    );
    let mut headers: HeaderEntries = serde_json::from_slice(&serde_json::to_vec(&merged)?)?;
    if let Some(scoped) = request
        .get("provider_specific_header")
        .filter(|value| !matches!(value, Json::Null))
    {
        let list = if let Json::List(entries) = scoped {
            entries.as_slice()
        } else {
            slice::from_ref(scoped)
        };
        let entries: Vec<ProviderSpecificHeader> =
            serde_json::from_slice(&serde_json::to_vec(list)?)?;
        headers.extend(provider_specific_headers(Some(&entries), Some("openai")));
    }
    if headers.is_empty() {
        headers.extend(globals.clone());
    }
    if request.contains_key("provider_affinity_header") {
        let affinity: AffinityParams = serde_json::from_value(serde_json::to_value(request)?)?;
        return Ok(add_provider_affinity_header(&headers, &affinity)?);
    }
    Ok(headers)
}
