use betterlite_db::autorouter_turn_sql::transaction::TurnFlag;
use betterlite_models::capture_rate::format::serialize_money;
use betterlite_server_inference::auto_router_rollups::LoggedTurn;
use chrono::NaiveDateTime;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::ProbeOutput;
use super::error::OperationError;
use super::random::InjectedRandom;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    turns: Vec<LoggedTurn>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Output {
    turns: Vec<Option<Record>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Amount(#[serde(serialize_with = "serialize_money")] Decimal);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    #[serde(rename = "api_key")]
    key_hash: String,
    session_id: String,
    router_name: String,
    router_type: String,
    model: String,
    turn_at: NaiveDateTime,
    total_tokens: i64,
    spend: Amount,
    saved_spend: Amount,
    classifier_cost: Amount,
    covered: TurnFlag,
    cache_hit: TurnFlag,
    cache_ttl_seconds: Option<i64>,
    cache_touched: TurnFlag,
    tier: Option<String>,
    baseline_model: Option<String>,
    savings_estimated_turns: i64,
    savings_estimated_actual_spend: Amount,
    savings_estimated_saved_spend: Amount,
    user_id: String,
}

pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let records = input
        .turns
        .iter()
        .map(LoggedTurn::transaction)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| OperationError::InvalidRequest {
            message: error.to_string(),
        })?;
    let turns = serde_json::to_vec(&records)
        .and_then(|bytes| serde_json::from_slice(&bytes))
        .map_err(|error| OperationError::InvalidRequest {
            message: error.to_string(),
        })?;
    Ok(ProbeOutput::AutoRouterRollups(Output { turns }))
}
