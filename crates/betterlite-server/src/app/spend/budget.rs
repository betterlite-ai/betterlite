use std::sync::Arc;

use betterlite_auth::auth_key_budgets::spend::SpendReadError;
use betterlite_auth::budget_counter::CounterEntityType;
use betterlite_auth::reservation_settlement::entry::ReservationEntry;
use betterlite_auth::reservation_settlement::error::SettlementError;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::spend_increments::error::SpendIncrementError;
use betterlite_auth::spend_writes::error::{LayersError, SpendWriteError};
use betterlite_logging::logging_interactions::reservation::{ReleaseFuture, ReservationRelease};
use betterlite_models::call_helpers::metadata::MetadataMap;
use betterlite_models::decisions::Json;
use betterlite_models::price_fields::decimal_lexeme::{DecimalLexemeError, parse_decimal_lexeme};
use betterlite_redis::request_batch::lock;
use rust_decimal::Decimal;
use thiserror::Error;

use crate::spend::settlement::ports::ReservationSettlement;
use crate::spend::startup::shadow::{ShadowReadFuture, ShadowSpend, ShadowWriteFuture};
use crate::state::shared::Shared;

mod tests;

// B4083's two callables over the one spend counter pair in shared.budget: get_current_spend reads it and increment_spend_counter adds to it
#[must_use]
pub fn shadow_spend(shared: &Shared) -> ShadowSpend {
    let counters = shared.budget.spend_counters();
    let reader = counters.as_ref().map(|pair| Arc::clone(&pair.reader));
    let writer = counters.map(|pair| pair.writer);
    ShadowSpend {
        read_spend: Arc::new(
            move |counter_key: String,
                  fallback_spend: Decimal,
                  max_budget: Decimal|
                  -> ShadowReadFuture {
                let source = reader.as_ref().map(Arc::clone);
                Box::pin(async move {
                    // another pod's counter may hold spend this pod never saw, so no reader refuses the read instead of answering the fallback
                    let Some(spend) = source else {
                        return Err(SpendReadError::Unverifiable { counter_key });
                    };
                    spend
                        .read_spend(&counter_key, fallback_spend, max_budget)
                        .await
                })
            },
        ),
        write_spend: Arc::new(
            move |counter_key: String, cost: Decimal| -> ShadowWriteFuture {
                let target = writer.as_ref().map(Arc::clone);
                Box::pin(async move {
                    let Some(counter) = target else {
                        let unavailable = SpendWriteError::from(LayersError::Unavailable);
                        return Err(SpendIncrementError::from(unavailable));
                    };
                    counter
                        .add_spend(&counter_key, cost)
                        .await
                        .map_err(SpendIncrementError::from)
                })
            },
        ),
    }
}

#[derive(Clone)]
pub struct InteractionRelease {
    settlement: Arc<dyn ReservationSettlement>,
}

#[must_use]
pub fn interaction_release(shared: &Shared) -> InteractionRelease {
    InteractionRelease {
        settlement: shared.budget.settlement(),
    }
}

#[derive(Debug, Error)]
pub enum InteractionReleaseError {
    #[error(transparent)]
    Reservation(#[from] ReservationPayloadError),
    #[error(transparent)]
    Settlement(#[from] SettlementError),
}

#[derive(Debug, Error)]
pub enum ReservationPayloadError {
    #[error("the budget reservation field {0} is missing")]
    Missing(String),
    #[error("the budget reservation field {0} must be {1}")]
    FieldType(String, &'static str),
    #[error("the budget reservation field {0} is not a decimal: {1}")]
    Decimal(String, #[source] DecimalLexemeError),
    #[error("the budget reservation field {0} has unknown entity type {1}")]
    EntityType(String, String),
}

impl ReservationRelease for InteractionRelease {
    type Error = InteractionReleaseError;

    fn release<'release>(
        &'release self,
        reservation: &'release MetadataMap,
    ) -> ReleaseFuture<'release, Self::Error> {
        Box::pin(async move {
            let handle = reservation_handle(reservation)?;
            self.settlement.release(&handle).await?;
            Ok(())
        })
    }
}

type PayloadResult<T> = Result<T, ReservationPayloadError>;

fn reservation_handle(fields: &MetadataMap) -> PayloadResult<ReservationHandle> {
    let reserved_cost = decimal_field(fields, "reserved_cost")?;
    let input_cost = decimal_field(fields, "input_cost")?;
    let finalized = bool_field(fields, "finalized")?;
    let callback_bound = bool_field(fields, "callback_bound")?;
    let entries = entries_field(fields)?;
    let handle = ReservationHandle::new(reserved_cost, entries, input_cost);
    let mut state = lock(&handle.0);
    state.finalized = finalized;
    state.callback_bound = callback_bound;
    drop(state);
    Ok(handle)
}

fn entries_field(fields: &MetadataMap) -> PayloadResult<Vec<ReservationEntry>> {
    match required(fields, "entries", "entries".to_owned())? {
        Json::Array(items) => items
            .iter()
            .enumerate()
            .map(|(index, item)| entry(&format!("entries[{index}]"), item))
            .collect(),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_) => {
            Err(wrong_type("entries".to_owned(), "a list"))
        }
    }
}

fn entry(path: &str, value: &Json) -> PayloadResult<ReservationEntry> {
    let Json::Object(fields) = value else {
        return Err(wrong_type(path.to_owned(), "an object"));
    };
    let entity_type = match required(fields, "entity_type", format!("{path}.entity_type"))? {
        Json::Text(name) => entity_type(name).ok_or_else(|| {
            ReservationPayloadError::EntityType(format!("{path}.entity_type"), name.clone())
        })?,
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
            return Err(wrong_type(format!("{path}.entity_type"), "a string"));
        }
    };
    let entity_id = match required(fields, "entity_id", format!("{path}.entity_id"))? {
        Json::Text(id) => id.clone(),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
            return Err(wrong_type(format!("{path}.entity_id"), "a string"));
        }
    };
    Ok(ReservationEntry {
        counter_key: optional_text(fields, path, "counter_key")?,
        entity_type,
        entity_id,
        reserved_cost: optional_decimal(fields, path, "reserved_cost")?,
        applied_adjustment: decimal_entry(fields, path, "applied_adjustment")?,
    })
}

fn optional_text(fields: &MetadataMap, parent: &str, key: &str) -> PayloadResult<Option<String>> {
    match fields.get(key) {
        Some(Json::Text(text)) => Ok(Some(text.clone())),
        None | Some(Json::Null) => Ok(None),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(wrong_type(format!("{parent}.{key}"), "a string"))
        }
    }
}

fn optional_decimal(
    fields: &MetadataMap,
    parent: &str,
    key: &str,
) -> PayloadResult<Option<Decimal>> {
    match fields.get(key) {
        Some(Json::Number(number)) => parse_decimal_lexeme(&number.to_string())
            .map(Some)
            .map_err(|source| ReservationPayloadError::Decimal(format!("{parent}.{key}"), source)),
        None | Some(Json::Null) => Ok(None),
        Some(Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            Err(wrong_type(format!("{parent}.{key}"), "a number"))
        }
    }
}

fn required<'map>(fields: &'map MetadataMap, key: &str, path: String) -> PayloadResult<&'map Json> {
    fields
        .get(key)
        .ok_or_else(|| ReservationPayloadError::Missing(path))
}

fn decimal_field(fields: &MetadataMap, key: &str) -> PayloadResult<Decimal> {
    decimal_value(required(fields, key, key.to_owned())?, key.to_owned())
}

fn decimal_entry(fields: &MetadataMap, parent: &str, key: &str) -> PayloadResult<Decimal> {
    let value = required(fields, key, format!("{parent}.{key}"))?;
    decimal_value(value, format!("{parent}.{key}"))
}

fn decimal_value(value: &Json, path: String) -> PayloadResult<Decimal> {
    match value {
        Json::Number(number) => parse_decimal_lexeme(&number.to_string())
            .map_err(|source| ReservationPayloadError::Decimal(path, source)),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => {
            Err(wrong_type(path, "a number"))
        }
    }
}

fn bool_field(fields: &MetadataMap, key: &str) -> PayloadResult<bool> {
    match required(fields, key, key.to_owned())? {
        Json::Bool(flag) => Ok(*flag),
        Json::Null | Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => {
            Err(wrong_type(key.to_owned(), "a boolean"))
        }
    }
}

fn wrong_type(path: String, expected: &'static str) -> ReservationPayloadError {
    ReservationPayloadError::FieldType(path, expected)
}

fn entity_type(name: &str) -> Option<CounterEntityType> {
    if let Some(kind) = CounterEntityType::from_litellm_name(name) {
        return Some(kind);
    }
    [
        CounterEntityType::Key,
        CounterEntityType::Team,
        CounterEntityType::TeamMember,
        CounterEntityType::User,
        CounterEntityType::EndUser,
        CounterEntityType::Tag,
        CounterEntityType::ModelAccessGroup,
        CounterEntityType::Organization,
        CounterEntityType::Project,
    ]
    .into_iter()
    .find(|kind| kind.wire_value() == name)
}

#[cfg(test)]
mod interaction_release_tests {
    use super::{ReservationPayloadError, reservation_handle};
    use betterlite_models::call_helpers::metadata::MetadataMap;
    use betterlite_models::decisions::Json;
    use betterlite_redis::request_batch::lock;
    use indexmap::IndexMap;
    use rust_decimal::Decimal;

    #[test]
    fn reservation_payload_is_checked_and_reconstructed() {
        assert!(matches!(
            reservation_handle(&MetadataMap::new()),
            Err(ReservationPayloadError::Missing(field)) if field == "reserved_cost"
        ));
        let entry = IndexMap::from([
            (String::from("entity_type"), Json::Text(String::from("key"))),
            (String::from("entity_id"), Json::Text(String::from("key-1"))),
            (
                String::from("applied_adjustment"),
                Json::Number(serde_json::Number::from(0_i64)),
            ),
        ]);
        let fields = MetadataMap::from([
            (
                String::from("reserved_cost"),
                Json::Number(serde_json::Number::from(2_i64)),
            ),
            (
                String::from("input_cost"),
                Json::Number(serde_json::Number::from(1_i64)),
            ),
            (String::from("finalized"), Json::Bool(false)),
            (String::from("callback_bound"), Json::Bool(true)),
            (
                String::from("entries"),
                Json::Array(vec![Json::Object(entry)]),
            ),
        ]);

        let handle = reservation_handle(&fields).expect("the reservation payload is valid");
        let state = lock(&handle.0);
        assert_eq!(state.reserved_cost, Decimal::from(2_i64));
        assert_eq!(state.input_cost, Decimal::from(1_i64));
        assert!(state.callback_bound);
        assert_eq!(state.entries[0].entity_id, "key-1");
    }
}
