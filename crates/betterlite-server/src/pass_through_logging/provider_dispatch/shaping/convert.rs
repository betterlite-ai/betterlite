use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_logging::logging_success::payload_state::STANDARD_LOGGING_OBJECT;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rust_decimal::Decimal;

use crate::pass_through_logging::response_payload::ResponseLoggingKwargs;

// The typed kwargs the chat-shaped leaves read, plus the entries only LiteLLM's dict would carry.
pub struct ChatKwargs {
    pub kwargs: ResponseLoggingKwargs,
    pub remainder: JsonObject,
}

// Splits LiteLLM's kwargs dict into the modeled keys and everything else, which the outcome puts back.
pub fn split_chat_kwargs(
    kwargs: &PassThroughLoggingKwargs,
    request_body: JsonObject,
) -> ChatKwargs {
    let mut remainder = kwargs.entries.clone();
    let response_cost = take_cost(&mut remainder);
    let model = take_text(&mut remainder, "model");
    let litellm_params = take_object(&mut remainder, "litellm_params").unwrap_or_default();
    let standard_logging_object = remainder.shift_remove(STANDARD_LOGGING_OBJECT);
    ChatKwargs {
        kwargs: ResponseLoggingKwargs {
            response_cost,
            model,
            litellm_params,
            standard_logging_object,
            passthrough_request_body: Some(request_body),
        },
        remainder,
    }
}

// Writes the leaf's typed kwargs over the entries the caller sent, so an untouched key survives.
#[must_use]
pub fn join_chat_kwargs(
    kwargs: ResponseLoggingKwargs,
    remainder: JsonObject,
) -> PassThroughLoggingKwargs {
    let mut entries = remainder;
    if let Some(cost) = kwargs.response_cost {
        entries.insert("response_cost".to_owned(), decimal_json(cost));
    }
    if let Some(model) = kwargs.model {
        entries.insert("model".to_owned(), Json::Text(model));
    }
    if !kwargs.litellm_params.is_empty() {
        entries.insert(
            "litellm_params".to_owned(),
            Json::Object(kwargs.litellm_params),
        );
    }
    if let Some(object) = kwargs.standard_logging_object {
        entries.insert(STANDARD_LOGGING_OBJECT.to_owned(), object);
    }
    PassThroughLoggingKwargs { entries }
}

// A cost may arrive as a JSON number or text; anything else stays in the remainder untouched.
fn take_cost(entries: &mut JsonObject) -> Option<Decimal> {
    let Some(value) = entries.shift_remove("response_cost") else {
        return None;
    };
    let parsed = match &value {
        Json::Number(number) => number.to_string().parse::<Decimal>().ok(),
        Json::Text(text) => text.parse::<Decimal>().ok(),
        Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_) => None,
    };
    if parsed.is_none() {
        entries.insert("response_cost".to_owned(), value);
    }
    parsed
}

// Only a text value reaches the typed model field; null takes the default and anything else is kept.
fn take_text(entries: &mut JsonObject, key: &'static str) -> Option<String> {
    let Some(value) = entries.shift_remove(key) else {
        return None;
    };
    match value {
        Json::Text(text) => Some(text),
        Json::Null => None,
        other @ (Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            entries.insert(key.to_owned(), other);
            None
        }
    }
}

// Only an object value reaches the typed model field; null takes the default and anything else is kept.
fn take_object(entries: &mut JsonObject, key: &'static str) -> Option<JsonObject> {
    let Some(value) = entries.shift_remove(key) else {
        return None;
    };
    match value {
        Json::Object(map) => Some(map),
        Json::Null => None,
        other @ (Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            entries.insert(key.to_owned(), other);
            None
        }
    }
}
