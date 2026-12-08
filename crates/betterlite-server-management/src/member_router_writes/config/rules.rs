use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::super::error::MemberRouterError;

const THINKING_KINDS: [&str; 3] = ["enabled", "disabled", "adaptive"];
const VERBOSITY: [&str; 3] = ["low", "medium", "high"];
const TOKEN_LIMIT: i64 = 1_000_000;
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

// pydantic's int also takes a JSON number written with a decimal point when its value is whole
fn integer(value: &Json) -> Option<i64> {
    match value {
        Json::Number(number) => number.as_i64().or_else(|| {
            number
                .as_f64()
                .and_then(|float| float.to_string().parse().ok())
        }),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => None,
    }
}

fn real(value: &Json) -> Option<f64> {
    match value {
        Json::Number(number) => number.as_f64(),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => None,
    }
}

fn check_text(value: &Json, field: &str) -> Result<(), MemberRouterError> {
    match value {
        Json::Null | Json::Text(_) => Ok(()),
        Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => Err(invalid(field)),
    }
}

fn check_one_of(value: &Json, field: &str, allowed: &[&str]) -> Result<(), MemberRouterError> {
    match value {
        Json::Null => Ok(()),
        Json::Text(name) if allowed.contains(&name.as_str()) => Ok(()),
        Json::Text(_) | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
            Err(invalid(field))
        }
    }
}

fn check_seed(value: &Json, field: &str) -> Result<(), MemberRouterError> {
    match value {
        Json::Null => Ok(()),
        Json::Number(_) if integer(value).is_some() => Ok(()),
        Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => {
            Err(invalid(field))
        }
    }
}

fn check_tokens(value: &Json, field: &str) -> Result<(), MemberRouterError> {
    let inside = integer(value).is_some_and(|limit| (1..=TOKEN_LIMIT).contains(&limit));
    match value {
        Json::Null => Ok(()),
        Json::Number(_) if inside => Ok(()),
        Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => {
            Err(invalid(field))
        }
    }
}

fn check_bounded(value: &Json, field: &str, low: f64, high: f64) -> Result<(), MemberRouterError> {
    let inside =
        real(value).is_some_and(|number| number.is_finite() && (low..=high).contains(&number));
    match value {
        Json::Null => Ok(()),
        Json::Number(_) if inside => Ok(()),
        Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => {
            Err(invalid(field))
        }
    }
}

fn check_thinking(value: &Json) -> Result<(), MemberRouterError> {
    let Json::Object(fields) = value else {
        if matches!(value, Json::Null) {
            return Ok(());
        }
        return Err(invalid("thinking"));
    };
    let mut has_type = false;
    for (key, inner) in fields {
        match key.as_str() {
            "type" => match inner {
                Json::Text(name) if THINKING_KINDS.contains(&name.as_str()) => has_type = true,
                Json::Null
                | Json::Bool(_)
                | Json::Number(_)
                | Json::List(_)
                | Json::Object(_)
                | Json::Text(_) => return Err(invalid("thinking.type")),
            },
            "budget_tokens" => check_tokens(inner, "thinking.budget_tokens")?,
            _ => return Err(invalid(&format!("thinking.{key}"))),
        }
    }
    if has_type {
        Ok(())
    } else {
        Err(invalid("thinking.type"))
    }
}

fn check_stop(value: &Json) -> Result<(), MemberRouterError> {
    match value {
        Json::Null | Json::Text(_) => Ok(()),
        Json::List(items) if items.iter().all(|item| matches!(item, Json::Text(_))) => Ok(()),
        Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => Err(invalid("stop")),
    }
}

pub(super) fn validate_params(params: &JsonObject) -> Result<(), MemberRouterError> {
    for (key, value) in params {
        match key.as_str() {
            "reasoning_effort" => check_text(value, key)?,
            "thinking" => check_thinking(value)?,
            "verbosity" => check_one_of(value, key, &VERBOSITY)?,
            "max_tokens" | "max_completion_tokens" | "max_output_tokens" => {
                check_tokens(value, key)?
            }
            "temperature" => check_bounded(value, key, 0.0, 2.0)?,
            "top_p" => check_bounded(value, key, 0.0, 1.0)?,
            "frequency_penalty" | "presence_penalty" => check_bounded(value, key, -2.0, 2.0)?,
            "seed" => check_seed(value, key)?,
            "stop" => check_stop(value)?,
            _ => return Err(invalid(key)),
        }
    }
    Ok(())
}

// _MemberRouterGenerationParams validates every tier entry's merged litellm_params with extra=forbid

fn jev_location(field: &str) -> String {
    format!("{JEV_FIELD}.{field}")
}

fn jev_text(fields: &JsonObject, field: &str) -> Result<Option<String>, MemberRouterError> {
    match fields.get(field) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(text)) => Ok(Some(text.clone())),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(invalid(&jev_location(field)))
        }
    }
}

fn jev_timer(fields: &JsonObject, field: &str) -> Result<(), MemberRouterError> {
    let Some(value) = fields.get(field) else {
        return Ok(());
    };
    let valid = match (field, value) {
        ("timeout_ms", Json::Number(_)) => integer(value).is_some_and(|number| number >= 1),
        ("circuit_breaker_enabled", Json::Bool(_)) => true,
        ("circuit_breaker_cooldown_seconds", Json::Number(_)) => {
            real(value).is_some_and(|number| number.is_finite() && number > 0.0)
        }
        (_, Json::Null) => true,
        (_, Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            false
        }
    };
    if valid {
        Ok(())
    } else {
        Err(invalid(&jev_location(field)))
    }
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
    for key in fields.keys() {
        if !JEV_KEYS.contains(&key.as_str()) {
            return Err(invalid(&jev_location(key)));
        }
    }
    let deployment = jev_text(fields, "deployment_name")?;
    if deployment.as_deref() == Some("") {
        return Err(invalid(&jev_location("deployment_name")));
    }
    let _model = jev_text(fields, "model")?;
    let api_key = jev_text(fields, "api_key")?;
    let api_base = jev_text(fields, "api_base")?;
    if api_key
        .as_deref()
        .is_some_and(|text| text.trim().is_empty())
    {
        return Err(invalid(&jev_location("api_key")));
    }
    jev_timer(fields, "timeout_ms")?;
    jev_timer(fields, "circuit_breaker_enabled")?;
    jev_timer(fields, "circuit_breaker_cooldown_seconds")?;
    let instructions = jev_text(fields, "instructions")?;
    if instructions
        .as_deref()
        .is_some_and(|text| text.trim().is_empty())
    {
        return Err(invalid(&jev_location("instructions")));
    }
    if deployment
        .as_deref()
        .is_some_and(|text| text.trim().is_empty())
    {
        return Err(invalid(""));
    }
    if deployment.is_some() && (api_key.is_some() || api_base.is_some()) {
        return Err(invalid(""));
    }
    if deployment.is_none() && api_base.is_some() && api_key.is_none() {
        return Err(invalid(""));
    }
    // _MemberJevClassifierConfig narrows both credential fields to None
    if api_key.is_some() {
        return Err(invalid("api_key"));
    }
    if api_base.is_some() {
        return Err(invalid("api_base"));
    }
    Ok(())
}
