use betterlite_models::decisions::Json;
use indexmap::IndexMap;

const REASONING_EFFORT: &str = "reasoning_effort";
const NESTED_EFFORT_CARRIERS: [&str; 2] = ["output_config", "reasoning"];

// Router._deployment_params_with_request_reasoning_override: the request's own effort outranks every native carrier.
#[must_use]
pub fn params_with_reasoning_override(
    deployment_params: &IndexMap<String, Json>,
    request_kwargs: &IndexMap<String, Json>,
) -> IndexMap<String, Json> {
    let mut sanitized = deployment_params.clone();
    if matches!(
        request_kwargs.get(REASONING_EFFORT),
        None | Some(Json::Null)
    ) {
        return sanitized;
    }
    drop(sanitized.shift_remove("thinking"));
    for carrier in NESTED_EFFORT_CARRIERS {
        pop_effort_from_nested_carrier(&mut sanitized, carrier);
    }
    let Some(stored_extra) = sanitized.get("extra_body") else {
        return sanitized;
    };
    let Json::Object(stored_map) = stored_extra else {
        return sanitized;
    };
    let mut extra_body = stored_map.clone();
    drop(extra_body.shift_remove(REASONING_EFFORT));
    drop(extra_body.shift_remove("thinking"));
    for carrier in NESTED_EFFORT_CARRIERS {
        pop_effort_from_nested_carrier(&mut extra_body, carrier);
    }
    if extra_body.is_empty() {
        drop(sanitized.shift_remove("extra_body"));
    } else {
        sanitized.insert("extra_body".to_owned(), Json::Object(extra_body));
    }
    sanitized
}

// _pop_effort_from_nested_carrier: drop the nested effort key, and the carrier once it is empty.
pub fn pop_effort_from_nested_carrier(params: &mut IndexMap<String, Json>, carrier: &str) {
    let Some(Json::Object(nested)) = params.get(carrier) else {
        return;
    };
    let mut sanitized = nested.clone();
    drop(sanitized.shift_remove("effort"));
    if sanitized.is_empty() {
        drop(params.shift_remove(carrier));
    } else {
        params.insert(carrier.to_owned(), Json::Object(sanitized));
    }
}

mod tests;
