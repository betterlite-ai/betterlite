use std::collections::BTreeMap;

use betterlite_context::agentic_loop_plan::{JsonMap, get_text};
use betterlite_core::api::chat_response_stream_tools::fields::object;
use betterlite_models::call_helpers::drop_params::normalize_drop_params;
use betterlite_models::controls::call_params::{RequestCall, TrustedCall, call_params};
use betterlite_models::decisions::Json;
use betterlite_models::headers::affinity::SessionMetadata;
use betterlite_openai::credentials::infer_openai_data_residency;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use serde_json::value::to_raw_value;

fn resolve_session(kwargs: &mut JsonMap) -> serde_json::Result<RequestCall> {
    let bucket = |name: &str| {
        let Some(raw) = kwargs.get(name) else {
            return Ok(None);
        };
        serde_json::from_str(raw.get())
    };
    let request = RequestCall {
        session_id: None,
        litellm_session_id: get_text(kwargs, "litellm_session_id"),
        litellm_trace_id: get_text(kwargs, "litellm_trace_id"),
        metadata: bucket("metadata")?,
        litellm_metadata: bucket("litellm_metadata")?,
    };
    // Forward the original JSON for the chosen metadata bucket so custom fields survive ID resolution.
    let resolved = call_params(&TrustedCall::default(), &request);
    if request
        .metadata
        .as_ref()
        .is_none_or(SessionMetadata::is_empty)
        && request
            .litellm_metadata
            .as_ref()
            .is_some_and(|bucket| !bucket.is_empty())
        && let Some(raw) = kwargs.get("litellm_metadata")
    {
        kwargs.insert("metadata".to_owned(), raw.clone());
    }
    for (name, value) in [
        ("litellm_session_id", resolved.litellm_session_id),
        ("litellm_trace_id", resolved.litellm_trace_id),
    ] {
        if let Some(id) = value {
            kwargs.insert(name.to_owned(), to_raw_value(&id)?);
        }
    }
    Ok(request)
}

// main.py passes the fixed fields even when unset. No main-loop counters or transport overrides enter this map.
const PROVIDER_FIELDS: &str = "api_key logger_fn litellm_call_id metadata model_info \
    proxy_server_request preset_cache_key no-log cost_per_second input_cost_per_second \
    input_cost_per_token output_cost_per_second output_cost_per_token cooldown_time \
    text_completion azure_ad_token_provider user_continue_message litellm_trace_id \
    litellm_session_id hf_model_name litellm_metadata disable_add_transform_inline_image_block \
    prompt_id prompt_variables ssl_verify merge_reasoning_content_in_choices api_version \
    azure_ad_token tenant_id client_id client_secret azure_username azure_password azure_scope \
    max_retries tpm rpm gigachat_scope gigachat_auth_url gigachat_access_token";

const SPARSE_FIELDS: &str = "aws_region_name aws_access_key_id aws_secret_access_key \
    aws_session_token aws_session_name aws_profile_name aws_role_name aws_web_identity_token \
    aws_sts_endpoint aws_external_id aws_session_tags aws_bedrock_runtime_endpoint \
    aws_bedrock_project_id provider_affinity_header";

pub(super) fn provider_kwargs(
    request: &RequestMap,
    model: &str,
    deployment_base: Option<&str>,
    global_timeout: Option<f64>,
    aliases: &BTreeMap<String, String>,
) -> serde_json::Result<JsonMap> {
    let mut kwargs = JsonMap::new();
    for name in PROVIDER_FIELDS.split_whitespace() {
        kwargs.insert(name.to_owned(), to_raw_value(&request.get(name))?);
    }
    for name in SPARSE_FIELDS.split_whitespace() {
        if let Some(value) = request.get(name) {
            kwargs.insert(name.to_owned(), to_raw_value(value)?);
        }
    }
    let base = text(request, "base_url")
        .or_else(|| text(request, "api_base"))
        .or(deployment_base);
    let region = infer_openai_data_residency(Some("openai"), base);
    kwargs.insert("api_base".to_owned(), to_raw_value(&base)?);
    kwargs.insert("model_alias_map".to_owned(), to_raw_value(aliases)?);
    kwargs.insert("data_residency".to_owned(), to_raw_value(&region)?);
    kwargs.insert("acompletion".to_owned(), to_raw_value(&true)?);
    kwargs.insert("custom_llm_provider".to_owned(), to_raw_value("openai")?);
    kwargs.insert(
        "completion_call_id".to_owned(),
        to_raw_value(&request.get("id"))?,
    );
    kwargs.insert("base_model".to_owned(), to_raw_value(&base_model(request))?);
    kwargs.insert(
        "custom_prompt_dict".to_owned(),
        to_raw_value(&prompt_dict(request, model))?,
    );
    defaults(request, &mut kwargs, global_timeout)?;
    apply_policy(request, &mut kwargs)?;
    Ok(kwargs)
}

fn defaults(
    request: &RequestMap,
    kwargs: &mut JsonMap,
    global_timeout: Option<f64>,
) -> serde_json::Result<()> {
    for name in [
        "allm_passthrough_route",
        "aembedding",
        "cost_per_query",
        "async_call",
    ] {
        kwargs.insert(name.to_owned(), to_raw_value(&Json::Null)?);
    }
    kwargs.insert(
        "stream_response".to_owned(),
        to_raw_value(&RequestMap::new())?,
    );
    let supplied = |key: &str| {
        request
            .get(key)
            .filter(|value| !matches!(value, Json::Null))
    };
    for name in [
        "verbose",
        "use_litellm_proxy",
        "litellm_request_debug",
        "use_xai_oauth",
    ] {
        let value = supplied(name).map_or_else(|| to_raw_value(&false), to_raw_value)?;
        kwargs.insert(name.to_owned(), value);
    }
    let force = supplied("force_timeout").map_or_else(|| to_raw_value(&600_u32), to_raw_value)?;
    kwargs.insert("force_timeout".to_owned(), force);
    let timeout = supplied("timeout")
        .or_else(|| supplied("request_timeout"))
        .map_or_else(
            || to_raw_value(&global_timeout.unwrap_or(600.0)),
            to_raw_value,
        )?;
    kwargs.insert("timeout".to_owned(), timeout);
    Ok(())
}

fn base_model(request: &RequestMap) -> Option<&str> {
    let metadata = request.get("metadata").and_then(object);
    text(request, "base_model").or_else(|| {
        [Some(request), metadata]
            .into_iter()
            .flatten()
            .find_map(|fields| {
                let info = fields.get("model_info").and_then(object)?;
                text(info, "base_model")
            })
    })
}

fn prompt_dict(request: &RequestMap, model: &str) -> RequestMap {
    let mut template = RequestMap::new();
    for name in [
        "initial_prompt_value",
        "roles",
        "final_prompt_value",
        "bos_token",
        "eos_token",
    ] {
        if let Some(value) = request
            .get(name)
            .filter(|value| !matches!(value, Json::Null))
        {
            template.insert(name.to_owned(), value.clone());
        }
    }
    if template.is_empty() {
        return RequestMap::new();
    }
    RequestMap::from([(model.to_owned(), Json::Object(template))])
}

fn apply_policy(request: &RequestMap, kwargs: &mut JsonMap) -> serde_json::Result<()> {
    let normalized = normalize_drop_params(request.get("drop_params"));
    kwargs.insert("drop_params".to_owned(), to_raw_value(&normalized)?);
    // Both original metadata buckets affect retries even when only one supplies session IDs.
    let metadata = resolve_session(kwargs)?;
    let routed = [metadata.metadata, metadata.litellm_metadata]
        .iter()
        .flatten()
        .any(|bucket| bucket.other.contains_key("model_group"));
    if routed {
        kwargs.insert("max_retries".to_owned(), to_raw_value(&0_u32)?);
    } else if let Some(retries) = request
        .get("num_retries")
        .filter(|value| !matches!(value, Json::Null))
    {
        kwargs.insert("max_retries".to_owned(), to_raw_value(retries)?);
    }
    Ok(())
}
