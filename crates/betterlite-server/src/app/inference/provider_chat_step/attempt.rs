use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::{mem, slice};

use betterlite_config::sections::drop_params::DeploymentDropPolicy;
use betterlite_context::agentic_loop_plan::{FollowupMessage, JsonMap};
use betterlite_core::api::chat_response_stream_tools::fields::object;
use betterlite_models::controls::control_options::CONTROL_OPTIONS_KEY;
use betterlite_models::decisions::Json;
use betterlite_models::headers::affinity::{AffinityParams, add_provider_affinity_header};
use betterlite_models::headers::provider_specific::{
    ProviderSpecificHeader, provider_specific_headers,
};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as Adapter};
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::request::HeaderEntries;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::completion_options::control::resolve_control_options;
use betterlite_sdk::completion_options::headers::merge_request_headers;
use opentelemetry::Context;
use serde_json::value::to_raw_value;

use super::error::ProviderStepError;
use super::kwargs::provider_kwargs;
use super::reasoning::map_reasoning_params;
use super::{ModelAliases, STARTUP_INDEX};
use crate::routes::chat::streaming::ChatCalls;

pub(super) struct PreparedInputs {
    pub(super) messages: Vec<FollowupMessage>,
    pub(super) params: JsonMap,
}

struct OpenAiAttempt {
    headers: HeaderEntries,
    inputs: Mutex<Option<serde_json::Result<PreparedInputs>>>,
}

// The SDK prepares the model-specific parameters inside dispatch. Only a buffered provider send reaches prepare.
pub(crate) struct ProviderAttempt {
    openai: Option<OpenAiAttempt>,
    pub(super) kwargs: JsonMap,
}

pub(crate) fn transport_only_base(deployment: &ChatDeployment, request: &RequestMap) -> bool {
    // RequestContext stamps the selected row's own base before the SDK bridge fills in a transport URL.
    let metadata = request.get("metadata").and_then(object);
    matches!(deployment.provider, Adapter::OpenAi { .. })
        && request.contains_key(STARTUP_INDEX)
        && matches!(
            metadata.and_then(|fields| fields.get("api_base")),
            Some(Json::Null)
        )
}

impl ProviderAttempt {
    pub(crate) async fn new(
        deployment: &mut ChatDeployment,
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
        apply_deployment_drops(request, &mut deployment.drop_policy);
        let headers = openai_headers(request, &calls.legacy.settings.headers)?;
        let base = text(request, "api_base");
        let kwargs = openai_kwargs(deployment, model, request, base, global_timeout)?;
        // The gateway's SDK target uses default settings, so supply the global flag to its model mapper.
        if deployment.global_drop_params {
            request.insert("drop_params".to_owned(), Json::Bool(true));
        }
        // A nested router record is neither a provider option nor a source of callback kwargs.
        request.shift_remove("litellm_params");
        map_reasoning_params(deployment, model, request, calls).await?;
        // Only the SDK dispatch needs the resolved base for bridge selection.
        if !deployment.api_base.is_empty() {
            request
                .entry("api_base".to_owned())
                .or_insert_with(|| Json::Text(deployment.api_base.clone()));
        }
        let openai = OpenAiAttempt {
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

fn apply_deployment_drops(request: &mut RequestMap, policy: &mut DeploymentDropPolicy) {
    if let Some(flag) = policy.drop_params
        && matches!(request.get("drop_params"), None | Some(Json::Null))
    {
        request.insert("drop_params".to_owned(), Json::Bool(flag));
    }
    // The SDK applies the effective list, including nested paths. The transport must not reapply flat drops.
    let paths = mem::take(&mut policy.additional_drop_params);
    if !paths.is_empty()
        && matches!(
            request.get("additional_drop_params"),
            None | Some(Json::Null)
        )
    {
        let drops = Json::List(paths.into_iter().map(Json::Text).collect());
        request.insert("additional_drop_params".to_owned(), drops);
    }
}

fn openai_kwargs(
    deployment: &ChatDeployment,
    model: &str,
    request: &RequestMap,
    base: Option<&str>,
    global_timeout: Option<f64>,
) -> Result<JsonMap, ProviderStepError> {
    let context = Context::current();
    let empty = BTreeMap::new();
    let aliases = context.get::<ModelAliases>().map_or(&empty, |map| &map.0);
    let mut kwargs = provider_kwargs(request, model, base, global_timeout, aliases)?;
    let control = resolve_control_options(request, model, Some(deployment.global_drop_params))?;
    if let Some(size) = control.stream_chunk_size {
        let options = BTreeMap::from([("stream_chunk_size", size)]);
        kwargs.insert(CONTROL_OPTIONS_KEY.to_owned(), to_raw_value(&options)?);
    }
    Ok(kwargs)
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
