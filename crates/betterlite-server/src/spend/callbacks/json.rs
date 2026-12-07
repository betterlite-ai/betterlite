use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::price_fields::decimal_lexeme::parse_decimal_lexeme;
use rust_decimal::Decimal;
use serde_json::Number;

use super::tracker::TrackError;

// the standard object's response_cost may be null, a number or a bool; any other type is a field error
pub(super) fn cost_of(value: Option<&Json>) -> Result<Option<Decimal>, TrackError> {
    match value {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Number(number)) => number_cost(number).map(Some),
        Some(Json::Bool(flag)) => Ok(Some(if *flag { Decimal::ONE } else { Decimal::ZERO })),
        Some(Json::Text(_) | Json::List(_) | Json::Object(_)) => Err(TrackError::FieldType {
            field: "response_cost",
        }),
    }
}

fn number_cost(number: &Number) -> Result<Decimal, TrackError> {
    parse_decimal_lexeme(&number.to_string()).map_err(|source| TrackError::Cost { source })
}

// a metadata amount that is not a number reads as absent, as the Python int/float checks do
pub(super) fn decimal_of(value: Option<&Json>) -> Option<Decimal> {
    match value {
        Some(Json::Number(number)) => parse_decimal_lexeme(&number.to_string()).ok(),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

pub(super) fn tag_slice(value: Option<&Json>) -> Option<&[Json]> {
    match value {
        Some(Json::List(items)) => Some(items),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_))
        | None => None,
    }
}

pub(super) fn data_values(tags: &[Json]) -> Result<Vec<JsonData>, TrackError> {
    let text = serde_json::to_string(tags).map_err(|source| TrackError::Json {
        field: "tags",
        source,
    })?;
    serde_json::from_str(&text).map_err(|source| TrackError::Json {
        field: "tags",
        source,
    })
}

pub(super) fn json_text(value: &Json) -> Result<String, TrackError> {
    serde_json::to_string(value).map_err(|source| TrackError::Json {
        field: "response_cost_failure_debug_info",
        source,
    })
}

pub(super) fn object_of(value: Option<&Json>) -> Option<&JsonObject> {
    match value {
        Some(Json::Object(fields)) => Some(fields),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    }
}

pub(super) fn text_of(value: Option<&Json>) -> Option<&str> {
    match value {
        Some(Json::Text(text)) => Some(text),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}
