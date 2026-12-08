use std::convert::Infallible;

use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::spend_bodies::session::ensure_datetime_utc;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_prompts::response_tool_calls::projections::ChatToolCall;
use betterlite_prompts::tool_spend::realtime_tool_call_names;
use chrono::Utc;
use rust_decimal::Decimal;

use super::event::SuccessCall;
use super::json::{data_values, tag_slice};
use super::ports::{CallbackSpend, CallbackSpendWrite, CounterAdapter};
use super::tracker::{CostTracker, TrackError};
use crate::spend::settlement::ports::SpendWrite;
use crate::spend::settlement::{SettlementInput, SettlementPorts, settle_spend_write};
use crate::spend_cache_update::cache_read_keys;

pub(super) struct Settlement<'call, 'spend> {
    pub call: &'call SuccessCall,
    pub kwargs: &'spend JsonObject,
    pub response: Option<&'spend JsonObject>,
    pub response_cost: Decimal,
    pub token: Option<&'spend str>,
    pub user_id: Option<&'spend str>,
    pub team_id: Option<&'spend str>,
    pub org_id: Option<&'spend str>,
    pub project_id: Option<&'spend str>,
    pub end_user_id: Option<&'spend str>,
    pub reservation: Option<&'spend ReservationHandle>,
    pub tags: Option<&'spend Json>,
    pub groups: &'spend [String],
}

// _update_database_and_spend_counters: the coordinator reconciles, writes, then increments the same counter batch
pub(super) async fn settle(
    tracker: &CostTracker,
    settlement: Settlement<'_, '_>,
) -> Result<bool, TrackError> {
    let tags = tag_slice(settlement.tags);
    let tag_data = tags.map(data_values).transpose()?;
    let group_data: Vec<JsonData> = settlement
        .groups
        .iter()
        .cloned()
        .map(JsonData::String)
        .collect();
    let read_keys = cache_read_keys(
        settlement.user_id,
        settlement.end_user_id,
        settlement.team_id,
        tags,
        Some(settlement.response_cost),
    );
    let input = input(&settlement, tag_data.as_deref(), &group_data, &read_keys);
    let response = settlement.response.cloned().map(Json::Object);
    let response_names = settlement.call.response.tool_call_names();
    let realtime_names = invoked_realtime_names(settlement.kwargs);
    let write = ChargedWrite {
        write: tracker.write.as_ref(),
        spend: callback_spend(
            &settlement,
            response.as_ref(),
            &response_names,
            &realtime_names,
        ),
    };
    let adapter = CounterAdapter {
        counters: tracker.counters.as_ref(),
    };
    let ports = SettlementPorts {
        reservations: tracker.reservations.as_ref(),
        batch: tracker.batch.as_ref(),
        cache: tracker.cache.as_ref(),
        counters: &adapter,
    };
    Ok(settle_spend_write(&input, &write, &ports).await?)
}

fn input<'spend>(
    settlement: &Settlement<'_, 'spend>,
    tags: Option<&'spend [JsonData]>,
    groups: &'spend [JsonData],
    read_keys: &'spend [String],
) -> SettlementInput<'spend> {
    SettlementInput {
        reservation: settlement.reservation,
        response_cost: settlement.response_cost,
        token: settlement.token,
        user_id: settlement.user_id,
        end_user_id: settlement.end_user_id,
        team_id: settlement.team_id,
        org_id: settlement.org_id,
        project_id: settlement.project_id,
        start_time: ensure_datetime_utc(settlement.call.start_time, &Utc),
        tags,
        model_access_groups: Some(groups),
        update_cache_read_keys: read_keys,
    }
}

// kwargs["realtime_tool_calls"] carries OpenAI tool calls, and an entry of another shape invokes nothing
#[must_use]
pub(crate) fn invoked_realtime_names(kwargs: &JsonObject) -> Vec<String> {
    let Some(Json::List(calls)) = kwargs.get("realtime_tool_calls") else {
        return Vec::new();
    };
    let mut parsed = Vec::new();
    for call in calls {
        let Ok(text) = serde_json::to_string(call) else {
            continue;
        };
        if let Ok(tool_call) = serde_json::from_str::<ChatToolCall>(&text) {
            parsed.push(tool_call);
        }
    }
    realtime_tool_call_names(&parsed)
}

const fn callback_spend<'spend>(
    settlement: &Settlement<'_, 'spend>,
    response: Option<&'spend Json>,
    response_names: &'spend [String],
    realtime_names: &'spend [String],
) -> CallbackSpend<'spend> {
    CallbackSpend {
        kwargs: settlement.kwargs,
        response,
        response_names,
        realtime_names,
        response_cost: settlement.response_cost,
        token: settlement.token,
        user_id: settlement.user_id,
        end_user_id: settlement.end_user_id,
        team_id: settlement.team_id,
        org_id: settlement.org_id,
        project_id: settlement.project_id,
        start_time: settlement.call.start_time,
        end_time: settlement.call.end_time,
    }
}

struct ChargedWrite<'write, 'spend> {
    write: &'write dyn CallbackSpendWrite,
    spend: CallbackSpend<'spend>,
}

impl SpendWrite for ChargedWrite<'_, '_> {
    type Error = Infallible;

    async fn update_database(&self) -> Result<bool, Infallible> {
        Ok(self.write.write(&self.spend).await)
    }
}
