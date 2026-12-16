use std::collections::BTreeSet;

use betterlite_context::non_default_params::Params;
use betterlite_core::api::responses_parameters::error::ResponsesParametersError;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::reasoning_models::{ReasoningPolicy, select_policy};

// Databricks parameter mapping is synchronous, unlike OpenAI's capability-aware Responses mapper.
// Keep this provider-specific gate until its trait can receive async model capabilities.
pub(super) fn map_gpt_5_sampling_params(
    params: &mut Params,
    model: &str,
    drop_params: bool,
) -> Result<(), ResponsesParametersError> {
    let resolved_model = model.rsplit('/').next().unwrap_or(model);
    if !is_gpt_5_model(resolved_model) {
        return Ok(());
    }

    let rejected = unsupported_sampling_params(params);
    if rejected.is_empty() {
        return Ok(());
    }
    if drop_params {
        for name in &rejected {
            params.remove(*name);
        }
        return Ok(());
    }

    Err(unsupported_sampling_error(resolved_model, &rejected))
}

fn unsupported_sampling_params(params: &Params) -> Vec<&'static str> {
    let rejected_temperature = params.get("temperature").is_some_and(|value| match value {
        JsonValue::Null => false,
        JsonValue::Number(number) => number.as_f64() != Some(1.0_f64),
        JsonValue::Bool(_) | JsonValue::Text(_) | JsonValue::Array(_) | JsonValue::Object(_) => {
            true
        }
    });
    let rejected_top_p = params.contains_key("top_p");
    let mut rejected = Vec::new();
    if rejected_temperature {
        rejected.push("temperature");
    }
    if rejected_top_p {
        rejected.push("top_p");
    }
    rejected
}

fn is_gpt_5_model(model: &str) -> bool {
    let catalog = CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    };
    matches!(
        select_policy(model, &catalog),
        ReasoningPolicy::Gpt5 | ReasoningPolicy::Gpt5Search
    )
}

fn unsupported_sampling_error(model: &str, rejected: &[&str]) -> ResponsesParametersError {
    ResponsesParametersError::UnsupportedParams {
        provider: String::from("databricks"),
        model: model.to_owned(),
        params: rejected.join(", "),
    }
}
