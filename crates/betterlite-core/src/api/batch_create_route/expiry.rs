use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde_json::Number;

use super::error::BatchCreateRouteError;

const EXPIRY_KEY: &str = "enforced_batch_output_expires_after";
const EXPIRY_ANCHOR: &str = "created_at";

// the team's enforced expiry replaces the request's output_expires_after, anchored at created_at
pub(super) fn enforce_team_expiry(
    data: &mut JsonObject,
    team_metadata: Option<&JsonObject>,
) -> Result<(), BatchCreateRouteError> {
    let enforced = match team_metadata.and_then(|metadata| metadata.get(EXPIRY_KEY)) {
        None | Some(Json::Null) => return Ok(()),
        Some(Json::Object(enforced)) => enforced,
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            return Err(BatchCreateRouteError::ExpiryMalformed);
        }
    };
    let (Some(anchor), Some(seconds)) = (enforced.get("anchor"), enforced.get("seconds")) else {
        return Err(BatchCreateRouteError::ExpiryMalformed);
    };
    if !matches!(anchor, Json::Text(text) if text == EXPIRY_ANCHOR) {
        return Err(BatchCreateRouteError::ExpiryAnchor {
            anchor: setting_text(anchor),
        });
    }
    let expiry = JsonObject::from([
        ("anchor".to_owned(), Json::Text(EXPIRY_ANCHOR.to_owned())),
        ("seconds".to_owned(), Json::Number(whole_seconds(seconds)?)),
    ]);
    data.insert("output_expires_after".to_owned(), Json::Object(expiry));
    Ok(())
}

// int(seconds): a whole number, a float cut toward zero, a bool, or integer text with outer whitespace
fn whole_seconds(seconds: &Json) -> Result<Number, BatchCreateRouteError> {
    let whole = match seconds {
        Json::Bool(flag) => Some(i64::from(*flag)),
        Json::Number(number) => number.as_i64().or_else(|| {
            number
                .as_f64()
                .filter(|value| value.is_finite())
                .and_then(|value| format!("{:.0}", value.trunc()).parse().ok())
        }),
        Json::Text(text) => text.trim().parse().ok(),
        Json::Null | Json::List(_) | Json::Object(_) => None,
    };
    whole
        .map(Number::from)
        .ok_or_else(|| BatchCreateRouteError::ExpirySeconds {
            seconds: setting_text(seconds),
        })
}

// the setting as the message names it: text as itself, any other value as its JSON
fn setting_text(value: &Json) -> String {
    match value {
        Json::Text(text) => text.clone(),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
            serde_json::to_string(value).unwrap_or_default()
        }
    }
}
