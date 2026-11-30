use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

pub const FALLBACK_FIELDS: [&str; 3] = [
    "fallbacks",
    "context_window_fallbacks",
    "content_policy_fallbacks",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FallbackDepthError {
    #[error("Rejected Request: fallback nesting exceeds the allowed validation depth.")]
    Exceeded,
}

// iter_request_fallback_targets filtered through _fallback_target_model_name: root and override, a mapping before its nested targets.
pub fn request_fallback_target_names(
    request_data: &JsonObject,
    max_fallbacks: i64,
) -> Result<Vec<String>, FallbackDepthError> {
    let override_fields = match request_data.get("router_settings_override") {
        Some(Json::Object(fields)) => Some(fields),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    };
    let mut names = Vec::new();
    for source in [Some(request_data), override_fields] {
        let Some(fields) = source else {
            continue;
        };
        for field in FALLBACK_FIELDS {
            targets(fields.get(field), max_fallbacks, 0, &mut names)?;
        }
    }
    Ok(names)
}

// The depth check runs before the type check, so an absent or scalar value at an excessive depth fails too.
fn targets(
    value: Option<&Json>,
    max_fallbacks: i64,
    depth: i64,
    names: &mut Vec<String>,
) -> Result<(), FallbackDepthError> {
    if depth > max_fallbacks.saturating_mul(2) {
        return Err(FallbackDepthError::Exceeded);
    }
    let Some(Json::List(items)) = value else {
        return Ok(());
    };
    for item in items {
        match item {
            Json::Text(text) => names.push(text.clone()),
            Json::Object(fields) => mapping(fields, max_fallbacks, depth, names)?,
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) => {}
        }
    }
    Ok(())
}

fn mapping(
    fields: &JsonObject,
    max_fallbacks: i64,
    depth: i64,
    names: &mut Vec<String>,
) -> Result<(), FallbackDepthError> {
    let values: Vec<&Json> = fields.values().collect();
    let all_lists = !values.is_empty() && values.iter().all(|value| matches!(value, Json::List(_)));
    if !all_lists && let Some(Json::Text(name)) = fields.get("model") {
        names.push(name.clone());
    }
    match fields.get("model") {
        Some(Json::Text(_)) => {
            // a mapping with a model string is traversed only through its three fallback fields
            for field in FALLBACK_FIELDS {
                targets(
                    fields.get(field),
                    max_fallbacks,
                    depth.saturating_add(1),
                    names,
                )?;
            }
        }
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => {
            for value in fields.values() {
                targets(Some(value), max_fallbacks, depth.saturating_add(1), names)?;
            }
        }
    }
    Ok(())
}
