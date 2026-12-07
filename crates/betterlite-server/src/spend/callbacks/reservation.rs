use betterlite_auth::budget_counter::CounterEntityType;
use betterlite_auth::reservation_settlement::entry::ReservationEntry;
use betterlite_auth::reservation_settlement::error::SettlementError;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_logging::reservation_binding::reservation_from_metadata;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::price_fields::decimal_lexeme::parse_decimal_lexeme;
use betterlite_redis::request_batch::lock;
use rust_decimal::Decimal;

use crate::spend::settlement::ports::ReservationSettlement;

// _get_budget_reservation_from_metadata over the stamped payload the auth handoff left on the request
#[must_use]
pub fn handle_from_metadata(metadata: &JsonObject) -> Option<ReservationHandle> {
    let fields = reservation_from_metadata(metadata)?;
    let entries = match fields.get("entries") {
        Some(Json::List(items)) => items.iter().filter_map(entry_from_json).collect(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_))
        | None => Vec::new(),
    };
    let reserved_cost = decimal(fields.get("reserved_cost")).unwrap_or(Decimal::ZERO);
    let input_cost = decimal(fields.get("input_cost")).unwrap_or(Decimal::ZERO);
    let handle = ReservationHandle::new(reserved_cost, entries, input_cost);
    let mut state = lock(&handle.0);
    state.finalized = boolean(fields.get("finalized"));
    state.callback_bound = boolean(fields.get("callback_bound"));
    drop(state);
    Some(handle)
}

// _release_budget_reservation outside the database write: a failed release reaches the outer catch unfinalized.
pub async fn release_reservation(
    reservations: &dyn ReservationSettlement,
    handle: Option<&ReservationHandle>,
) -> Result<(), SettlementError> {
    match handle {
        Some(reservation) => reservations.release(reservation).await,
        None => Ok(()),
    }
}

fn entry_from_json(value: &Json) -> Option<ReservationEntry> {
    let Json::Object(fields) = value else {
        return None;
    };
    let entity_type = match fields.get("entity_type") {
        Some(Json::Text(name)) => entity_type(name)?,
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => return None,
    };
    let entity_id = match fields.get("entity_id") {
        Some(Json::Text(id)) => id.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => return None,
    };
    let counter_key = match fields.get("counter_key") {
        Some(Json::Text(key)) => Some(key.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    };
    Some(ReservationEntry {
        counter_key,
        entity_type,
        entity_id,
        reserved_cost: decimal(fields.get("reserved_cost")),
        applied_adjustment: decimal(fields.get("applied_adjustment")).unwrap_or(Decimal::ZERO),
    })
}

fn entity_type(name: &str) -> Option<CounterEntityType> {
    match name {
        "key" => Some(CounterEntityType::Key),
        "team" => Some(CounterEntityType::Team),
        "team_member" => Some(CounterEntityType::TeamMember),
        "user" => Some(CounterEntityType::User),
        "end_user" => Some(CounterEntityType::EndUser),
        "tag" => Some(CounterEntityType::Tag),
        "model_access_group" => Some(CounterEntityType::ModelAccessGroup),
        "organization" => Some(CounterEntityType::Organization),
        "project" => Some(CounterEntityType::Project),
        _ => None,
    }
}

fn decimal(value: Option<&Json>) -> Option<Decimal> {
    match value {
        Some(Json::Number(number)) => parse_decimal_lexeme(&number.to_string()).ok(),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

fn boolean(value: Option<&Json>) -> bool {
    matches!(value, Some(Json::Bool(true)))
}
