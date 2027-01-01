use std::sync::{Mutex, PoisonError};
use std::{mem, slice};

use betterlite_context::agentic_loop_plan::JsonMap;
use betterlite_core::api::chat_response_stream_tools::fields::object;
use betterlite_models::decisions::Json;
use betterlite_models::headers::affinity::{AffinityParams, add_provider_affinity_header};
use betterlite_models::headers::provider_specific::{
    ProviderSpecificHeader, provider_specific_headers,
};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::Provider as Adapter;
use betterlite_openai::request::HeaderEntries;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::completion_options::headers::merge_request_headers;

use super::error::ProviderStepError;

// The SDK prepares the model-specific parameters inside dispatch. Only a buffered provider send reaches prepare.
pub(crate) enum ProviderAttempt {
    Other,
    OpenAi {
        headers: HeaderEntries,
        params: Mutex<Option<serde_json::Result<JsonMap>>>,
    },
}

impl ProviderAttempt {
    pub(crate) fn new(
        provider: &Adapter,
        request: &mut RequestMap,
        global_drop_params: bool,
    ) -> Result<Self, ProviderStepError> {
        match provider {
            Adapter::Unsupported { .. } => Ok(Self::Other),
            Adapter::OpenAi { .. } => {
                // The gateway's SDK target uses default settings, so supply the global flag to its model mapper.
                if global_drop_params {
                    request.insert("drop_params".to_owned(), Json::Bool(true));
                }
                // A nested router record is neither a provider option nor a source of callback kwargs.
                request.shift_remove("litellm_params");
                Ok(Self::OpenAi {
                    headers: openai_headers(request)?,
                    params: Mutex::default(),
                })
            }
        }
    }

    pub(crate) fn prepare(&self, request: &mut ChatRequest) {
        request.model = None;
        if let Self::OpenAi { headers, params } = self {
            let inputs = openai_params(request, headers);
            *params.lock().unwrap_or_else(PoisonError::into_inner) = Some(inputs);
        }
    }

    pub(super) fn take_params(&self) -> serde_json::Result<Option<JsonMap>> {
        match self {
            Self::Other => Ok(None),
            Self::OpenAi { params, .. } => params
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .transpose(),
        }
    }
}

fn openai_params(
    request: &mut ChatRequest,
    headers: &HeaderEntries,
) -> serde_json::Result<JsonMap> {
    // OpenAI pops stream_options even when a deployment hook buffered a streaming request.
    request.stream_options = None;
    if !headers.is_empty() {
        // ChatRequest stores ordered header maps as JSON text and serializes them back as objects.
        let merged = serde_json::to_value(serde_json::to_string(headers)?)?;
        request
            .passthrough
            .insert("extra_headers".to_owned(), merged);
    }
    // The loop already has the conversation. Avoid encoding a second copy for each recursive search.
    let messages = mem::take(&mut request.messages);
    let encoded = serde_json::to_vec(request);
    request.messages = messages;
    let mut params: JsonMap = serde_json::from_slice(&encoded?)?;
    params.shift_remove("messages");
    params.shift_remove("stream");
    Ok(params)
}

fn openai_headers(request: &RequestMap) -> Result<HeaderEntries, ProviderStepError> {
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
    if request.contains_key("provider_affinity_header") {
        let affinity: AffinityParams = serde_json::from_value(serde_json::to_value(request)?)?;
        return Ok(add_provider_affinity_header(&headers, &affinity)?);
    }
    Ok(headers)
}
