use betterlite_config::sections::deployment_request_params::DeploymentRequestParams;
use betterlite_context::reasoning_override::params_with_reasoning_override;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde_json::Value;

use crate::chat::ChatRequest;

use super::ChatDeployment;

const REASONING_EFFORT: &str = "reasoning_effort";
// a LiteLLM param the xAI config reads from the merged kwargs, so it rides the passthrough and never reaches a provider body
const XAI_OAUTH: &str = "use_xai_oauth";
// the deployment keys ChatRequest keeps as JSON, so the merge writes them into the passthrough as the client's own value would be
const PASSTHROUGH_KEYS: [&str; 21] = [
    "stop",
    "logit_bias",
    "response_format",
    "tools",
    "tool_choice",
    "modalities",
    "prediction",
    "audio",
    "functions",
    "function_call",
    "thinking",
    "web_search_options",
    "prompt_cache_key",
    "prompt_cache_retention",
    "safety_identifier",
    "verbosity",
    "store",
    "metadata",
    "reasoning",
    "output_config",
    "extra_body",
];

// LiteLLM merges the deployment's params under the caller's kwargs, so a request value wins
#[must_use]
pub fn merged_request(deployment: &ChatDeployment, request: &ChatRequest) -> ChatRequest {
    let params = &deployment.request_params;
    let carriers = params_with_reasoning_override(&json_params(params), &request_effort(request));
    let mut merged = request.clone();
    fill_typed(&mut merged, params);
    for name in PASSTHROUGH_KEYS {
        if request_sets(request, name) {
            continue;
        }
        let Some(value) = carriers.get(name) else {
            continue;
        };
        merged
            .passthrough
            .insert(name.to_owned(), wire_value(value));
    }
    if deployment.use_xai_oauth && !request_sets(request, XAI_OAUTH) {
        merged
            .passthrough
            .insert(XAI_OAUTH.to_owned(), Value::Bool(true));
    }
    merged
}

// the scalar deployment params ChatRequest types itself, filled only where the request leaves them out
fn fill_typed(merged: &mut ChatRequest, params: &DeploymentRequestParams) {
    fill(
        &mut merged.reasoning_effort,
        params.reasoning_effort.as_ref(),
    );
    fill(&mut merged.temperature, params.temperature.as_ref());
    fill(&mut merged.top_p, params.top_p.as_ref());
    fill(
        &mut merged.presence_penalty,
        params.presence_penalty.as_ref(),
    );
    fill(
        &mut merged.frequency_penalty,
        params.frequency_penalty.as_ref(),
    );
    fill(&mut merged.choice_count, params.choice_count.as_ref());
    fill(&mut merged.max_tokens, params.max_tokens.as_ref());
    fill(
        &mut merged.max_completion_tokens,
        params.max_completion_tokens.as_ref(),
    );
    fill(&mut merged.seed, params.seed.as_ref());
    fill(&mut merged.logprobs, params.logprobs.as_ref());
    fill(&mut merged.top_logprobs, params.top_logprobs.as_ref());
    fill(&mut merged.user, params.user.as_ref());
    fill(&mut merged.service_tier, params.service_tier.as_ref());
    fill(
        &mut merged.parallel_tool_calls,
        params.parallel_tool_calls.as_ref(),
    );
}

fn fill<T>(merged: &mut Option<T>, declared: Option<&T>)
where
    T: Clone,
{
    if merged.is_none()
        && let Some(value) = declared
    {
        *merged = Some(value.clone());
    }
}

// the deployment's JSON-valued params, the ones the reasoning override sanitizes before the merge
fn json_params(params: &DeploymentRequestParams) -> IndexMap<String, Json> {
    let mut map = IndexMap::new();
    put_structured(&mut map, params);
    put_text_params(&mut map, params);
    map
}

fn put_structured(map: &mut IndexMap<String, Json>, params: &DeploymentRequestParams) {
    put(map, "stop", params.stop.as_ref());
    put(map, "logit_bias", params.logit_bias.as_ref());
    put(map, "response_format", params.response_format.as_ref());
    put(map, "tools", params.tools.as_ref());
    put(map, "tool_choice", params.tool_choice.as_ref());
    if let Some(items) = &params.modalities {
        let modalities = items.iter().map(|item| Json::Text(item.clone())).collect();
        map.insert(String::from("modalities"), Json::List(modalities));
    }
    put(map, "prediction", params.prediction.as_ref());
    put(map, "audio", params.audio.as_ref());
    put(map, "functions", params.functions.as_ref());
    put(map, "function_call", params.function_call.as_ref());
    put(map, "thinking", params.thinking.as_ref());
    put(
        map,
        "web_search_options",
        params.web_search_options.as_ref(),
    );
    put(map, "metadata", params.metadata.as_ref());
    put(map, "reasoning", params.reasoning.as_ref());
    put(map, "output_config", params.output_config.as_ref());
    put(map, "extra_body", params.extra_body.as_ref());
}

fn put_text_params(map: &mut IndexMap<String, Json>, params: &DeploymentRequestParams) {
    put_text(map, "prompt_cache_key", params.prompt_cache_key.as_deref());
    put_text(
        map,
        "prompt_cache_retention",
        params.prompt_cache_retention.as_deref(),
    );
    put_text(
        map,
        "safety_identifier",
        params.safety_identifier.as_deref(),
    );
    put_text(map, "verbosity", params.verbosity.as_deref());
    if let Some(value) = params.store {
        map.insert(String::from("store"), Json::Bool(value));
    }
}

fn put(map: &mut IndexMap<String, Json>, name: &str, declared: Option<&Json>) {
    if let Some(value) = declared {
        map.insert(name.to_owned(), value.clone());
    }
}

fn put_text(map: &mut IndexMap<String, Json>, name: &str, declared: Option<&str>) {
    if let Some(value) = declared {
        map.insert(name.to_owned(), Json::Text(value.to_owned()));
    }
}

// the request kwargs the override reads: only the request's own top-level reasoning_effort outranks a deployment carrier
fn request_effort(request: &ChatRequest) -> IndexMap<String, Json> {
    request
        .reasoning_effort
        .iter()
        .map(|effort| (String::from(REASONING_EFFORT), Json::Text(effort.clone())))
        .collect()
}

// a key the request sets keeps its value, even one the deployment also sets
fn request_sets(request: &ChatRequest, name: &str) -> bool {
    match name {
        "stop" => request.stop.is_some(),
        "tools" => request.tools.is_some(),
        "tool_choice" => request.tool_choice.is_some(),
        "response_format" => request.response_format.is_some(),
        _ => matches!(request.passthrough.get(name), Some(value) if !value.is_null()),
    }
}

fn wire_value(value: &Json) -> Value {
    match value {
        Json::Null => Value::Null,
        Json::Bool(flag) => Value::Bool(*flag),
        Json::Number(number) => Value::Number(number.clone()),
        Json::Text(text) => Value::String(text.clone()),
        Json::List(items) => Value::Array(items.iter().map(wire_value).collect()),
        Json::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(name, nested)| (name.clone(), wire_value(nested)))
                .collect(),
        ),
    }
}
