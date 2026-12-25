use betterlite_logging::fields::usage::parse::usage_from_mapping;
use betterlite_logging::fields::usage::project::usage_json;
use betterlite_logging::fields::usage::{Usage, UsageError};
use betterlite_models::decisions::{Extra, Json};
use rust_decimal::Decimal;

use crate::api::responses_usage::{ResponsesUsageError, UsageInput, normalize_and_project};
// ast-grep-ignore: no-long-names
use crate::helpers::set_response_cost_in_hidden_params as record_cost;

pub(super) fn terminal(event: &Extra) -> Option<&Json> {
    let Json::Text(kind) = event.get("type")? else {
        return None;
    };
    match kind.as_str() {
        "response.completed" | "response.incomplete" | "response.failed" => event
            .get("response")
            .filter(|value| matches!(value, Json::Object(_))),
        _ => None,
    }
}

pub(super) fn assemble_responses_event(event: &Extra) -> Option<Json> {
    let Json::Object(response) = terminal(event)? else {
        return None;
    };
    let mut assembled = response.clone();
    if let Some(Json::Object(usage)) = response.get("usage") {
        if let Some(amount) = provider_cost(usage) {
            let mut hidden = match assembled.shift_remove("_hidden_params") {
                Some(Json::Object(fields)) => fields,
                Some(_) | None => Extra::new(),
            };
            record_cost(&mut hidden, Some(amount));
            assembled.insert("_hidden_params".to_owned(), Json::Object(hidden));
        }
        if let Some(chat) = chat_usage(usage) {
            assembled.insert("usage".to_owned(), chat);
        }
    }
    Some(Json::Object(assembled))
}

fn provider_cost(usage: &Extra) -> Option<Decimal> {
    let cost = usage.get("cost")?;
    let amount = if let Json::Object(fields) = cost {
        fields.get("total_cost")?
    } else {
        cost
    };
    let Json::Number(number) = amount else {
        return None;
    };
    let text = number.to_string();
    Decimal::from_str_exact(&text)
        .or_else(|_| Decimal::from_scientific(&text))
        .ok()
}

// get_usage_as_dict turns a Responses usage into chat Usage for the payload, so the server's payload builder takes this as its converter
pub fn logging_usage(usage: &Extra) -> Result<Usage, UsageError> {
    let projected = chat_projection(usage).map_err(|error| UsageError::ProviderConversion {
        reason: error.to_string(),
    })?;
    usage_from_mapping(&projected)
}

fn chat_projection(usage: &Extra) -> Result<Extra, ResponsesUsageError> {
    let input = serde_json::to_value(usage)?;
    let projected = normalize_and_project(UsageInput::Mapping(&input))?;
    serde_json::from_value(projected).map_err(ResponsesUsageError::from)
}

// The logging dump includes null token details even where the API projection omits them.
pub(super) fn chat_usage(usage: &Extra) -> Option<Json> {
    let mapping = chat_projection(usage)
        .inspect_err(
            |error| tracing::warn!(%error, "Could not convert Responses usage for logging"),
        )
        .ok()?;
    match usage_from_mapping(&mapping) {
        Ok(parsed) => Some(usage_json(&parsed)),
        Err(error) => {
            tracing::warn!(%error, "Could not format chat usage for logging");
            Some(Json::Object(mapping))
        }
    }
}
