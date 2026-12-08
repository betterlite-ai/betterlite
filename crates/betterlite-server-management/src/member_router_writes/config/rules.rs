use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::super::error::MemberRouterError;

const THINKING_KINDS: [&str; 3] = ["enabled", "disabled", "adaptive"];
const VERBOSITY: [&str; 3] = ["low", "medium", "high"];
const TOKEN_LIMIT: f64 = 1_000_000.0;
const JEV_FIELD: &str = "jev_classifier_config";
const JEV_KEYS: [&str; 8] = [
    "deployment_name",
    "model",
    "api_key",
    "api_base",
    "timeout_ms",
    "instructions",
    "circuit_breaker_enabled",
    "circuit_breaker_cooldown_seconds",
];

fn invalid(location: &str) -> MemberRouterError {
    MemberRouterError::InvalidConfig {
        location: location.to_owned(),
    }
}

// pydantic's float field, which also takes a JSON number written as an integer
fn number(value: &Json) -> Option<f64> {
    match value {
        Json::Number(number) => number.as_f64(),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => None,
    }
}

fn check_thinking(value: &Json) -> Result<(), MemberRouterError> {
    let Json::Object(fields) = value else {
        if matches!(value, Json::Null) {
            return Ok(());
        }
        return Err(invalid("thinking"));
    };
    if !fields.contains_key("type") {
        return Err(invalid("thinking.type"));
    }
    for (key, inner) in fields {
        match key.as_str() {
            "type" => {
                let known =
                    matches!(inner, Json::Text(name) if THINKING_KINDS.contains(&name.as_str()));
                if !known {
                    return Err(invalid("thinking.type"));
                }
            }
            "budget_tokens" => {
                if !within(inner, Bound::Whole(1.0, TOKEN_LIMIT)) {
                    return Err(invalid("thinking.budget_tokens"));
                }
            }
            _ => return Err(invalid(&format!("thinking.{key}"))),
        }
    }
    Ok(())
}

// one numeric bound: a whole number in range, a decimal in range, or a magnitude
enum Bound {
    Whole(f64, f64),
    Decimal(f64, f64),
    Magnitude(f64),
}

fn within(value: &Json, bound: Bound) -> bool {
    let Some(number) = number(value) else {
        return matches!(value, Json::Null);
    };
    if !number.is_finite() {
        return false;
    }
    match bound {
        Bound::Whole(low, high) => number.fract() == 0.0 && (low..=high).contains(&number),
        Bound::Decimal(low, high) => (low..=high).contains(&number),
        Bound::Magnitude(limit) => number.abs() <= limit,
    }
}

// _MemberRouterGenerationParams' per-key rule; false means the type or bound is wrong
fn accepted_param(key: &str, value: &Json) -> Result<bool, MemberRouterError> {
    match key {
        "reasoning_effort" => Ok(matches!(value, Json::Null | Json::Text(_))),
        "verbosity" => Ok(matches!(value, Json::Null)
            || matches!(value, Json::Text(name) if VERBOSITY.contains(&name.as_str()))),
        "max_tokens" | "max_completion_tokens" | "max_output_tokens" => {
            Ok(within(value, Bound::Whole(1.0, TOKEN_LIMIT)))
        }
        "temperature" => Ok(within(value, Bound::Decimal(0.0, 2.0))),
        "top_p" => Ok(within(value, Bound::Decimal(0.0, 1.0))),
        "frequency_penalty" | "presence_penalty" => Ok(within(value, Bound::Magnitude(2.0))),
        "seed" => Ok(within(
            value,
            Bound::Whole(f64::NEG_INFINITY, f64::INFINITY),
        )),
        "stop" => Ok(matches!(value, Json::Null | Json::Text(_))
            || matches!(value, Json::List(items) if items.iter().all(|item| matches!(item, Json::Text(_))))),
        "thinking" => {
            check_thinking(value)?;
            Ok(true)
        }
        _ => Err(invalid(key)),
    }
}

// _MemberRouterGenerationParams: the generation settings a tier entry may carry, with extra=forbid
pub(super) fn validate_params(params: &JsonObject) -> Result<(), MemberRouterError> {
    for (key, value) in params {
        if !accepted_param(key, value)? {
            return Err(invalid(key));
        }
    }
    Ok(())
}

// JevClassifierConfig's scalar settings; a null takes the field's default
fn jev_scalar_ok(key: &str, inner: &Json) -> bool {
    match key {
        "timeout_ms" => within(inner, Bound::Whole(1.0, f64::INFINITY)),
        "circuit_breaker_enabled" => matches!(inner, Json::Null | Json::Bool(_)),
        "circuit_breaker_cooldown_seconds" => {
            matches!(inner, Json::Null)
                || number(inner).is_some_and(|number| number.is_finite() && number > 0.0)
        }
        _ => false,
    }
}

// a Jev text field, with the non-empty rules the base model's validators apply
fn jev_text(key: &str, inner: &Json) -> Result<Option<String>, MemberRouterError> {
    let text = match inner {
        Json::Null => None,
        Json::Text(text) => Some(text.clone()),
        Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
            return Err(invalid(&format!("{JEV_FIELD}.{key}")));
        }
    };
    let blank = (key == "deployment_name" && text.as_deref() == Some(""))
        || ((key == "api_key" || key == "instructions")
            && text.as_deref().is_some_and(|text| text.trim().is_empty()));
    if blank {
        return Err(invalid(&format!("{JEV_FIELD}.{key}")));
    }
    Ok(text)
}

#[derive(Default)]
struct JevFields {
    deployment: Option<String>,
    api_key: Option<String>,
    api_base: Option<String>,
}

fn collect_jev(fields: &JsonObject) -> Result<JevFields, MemberRouterError> {
    let mut collected = JevFields::default();
    for (key, inner) in fields {
        if !JEV_KEYS.contains(&key.as_str()) {
            return Err(invalid(&format!("{JEV_FIELD}.{key}")));
        }
        match key.as_str() {
            "timeout_ms" | "circuit_breaker_enabled" | "circuit_breaker_cooldown_seconds" => {
                if !jev_scalar_ok(key, inner) {
                    return Err(invalid(&format!("{JEV_FIELD}.{key}")));
                }
            }
            _ => {
                let value = jev_text(key, inner)?;
                match key.as_str() {
                    "deployment_name" => collected.deployment = value,
                    "api_key" => collected.api_key = value,
                    "api_base" => collected.api_base = value,
                    "model" | "instructions" => {}
                    _ => {}
                }
            }
        }
    }
    Ok(collected)
}

// the base model's cross-field rules, then _MemberJevClassifierConfig narrowing the credentials to none
fn check_jev_credentials(collected: &JevFields) -> Result<(), MemberRouterError> {
    if collected
        .deployment
        .as_deref()
        .is_some_and(|text| text.trim().is_empty())
    {
        return Err(invalid(""));
    }
    if collected.deployment.is_some()
        && (collected.api_key.is_some() || collected.api_base.is_some())
    {
        return Err(invalid(""));
    }
    if collected.deployment.is_none() && collected.api_base.is_some() && collected.api_key.is_none()
    {
        return Err(invalid(""));
    }
    if collected.api_key.is_some() {
        return Err(invalid(&format!("{JEV_FIELD}.api_key")));
    }
    Ok(())
}

// JevClassifierConfig's base rules, then _MemberJevClassifierConfig over the dumped config
pub(super) fn validate_jev(raw: &JsonObject) -> Result<(), MemberRouterError> {
    let Some(value) = raw.get(JEV_FIELD) else {
        return Ok(());
    };
    let Json::Object(fields) = value else {
        if matches!(value, Json::Null) {
            return Ok(());
        }
        return Err(invalid(JEV_FIELD));
    };
    let collected = collect_jev(fields)?;
    check_jev_credentials(&collected)
}
