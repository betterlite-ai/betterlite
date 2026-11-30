use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::guardrails::callback_caps::traits::{CallInfo, HeadersContext};

const CUSTOM_LLM_PROVIDER: &str = "custom_llm_provider";
const API_BASE: &str = "api_base";
const MODEL_ID: &str = "model_id";
const METADATA: &str = "metadata";
const LITELLM_METADATA: &str = "litellm_metadata";
const MODEL_INFO: &str = "model_info";

// LiteLLM's ProxyLogging.post_call_response_headers_hook
pub async fn response_headers_hook(
    data: &JsonMap,
    user_api_key_dict: &UserAPIKeyAuth,
    response: &JsonValue,
    request_headers: Option<&BTreeMap<String, String>>,
    capabilities: &CallbackCapabilities,
) -> BTreeMap<String, String> {
    let mut merged = BTreeMap::new();
    if !capabilities.has_post_call_response_headers {
        return merged;
    }
    let call_info = build_call_info(data, response);
    for callback in &capabilities.resolved_callbacks {
        let overrides = callback.overrides();
        if !overrides.headers.response_headers {
            continue;
        }
        let context = HeadersContext {
            request_headers,
            call_info: overrides.headers.accepts_call_info.then_some(&call_info),
        };
        match callback
            .response_headers(data, user_api_key_dict, response, &context)
            .await
        {
            Ok(headers) => merged.extend(headers),
            Err(error) => {
                tracing::error!("Error in post_call_response_headers_hook: {error}");
                return merged;
            }
        }
    }
    merged
}

// LiteLLM's _build_litellm_call_info; everything it reads is optional in the response
fn build_call_info(data: &JsonMap, response: &JsonValue) -> CallInfo {
    let hidden = response
        .get("_hidden_params")
        .and_then(JsonValue::as_object);
    let top = response.as_object();
    CallInfo {
        custom_llm_provider: text_field(hidden, CUSTOM_LLM_PROVIDER)
            .or_else(|| text_field(top, CUSTOM_LLM_PROVIDER)),
        model_info: Some(model_info(data)),
        api_base: text_field(hidden, API_BASE),
        model_id: text_field(hidden, MODEL_ID),
    }
}

// Chat writes metadata, responses writes litellm_metadata, and the first model_info wins
fn model_info(data: &JsonMap) -> JsonMap {
    model_info_field(data.get(METADATA))
        .or_else(|| model_info_field(data.get(LITELLM_METADATA)))
        .unwrap_or_default()
}

fn model_info_field(bucket: Option<&JsonValue>) -> Option<JsonMap> {
    bucket
        .and_then(JsonValue::as_object)
        .and_then(|fields| fields.get(MODEL_INFO))
        .and_then(JsonValue::as_object)
        .cloned()
}

fn text_field(fields: Option<&JsonMap>, key: &str) -> Option<String> {
    fields
        .and_then(|bucket| bucket.get(key))
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
}
