use betterlite_core::cost::context::storage::store_cost_breakdown;
use betterlite_core::cost::prepare::TypedResponse;
use betterlite_core::cost::recording::{RecordInput, RecordResponse};
use betterlite_core::cost::usage::{BillingUsage, ResponseKind};
use betterlite_logging::cost_breakdown::CostBreakdownInput;
use betterlite_logging::fields::usage::Usage;
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;
use betterlite_models::cost_breakdown::CostBreakdown;
use betterlite_models::decisions::Json;
use rust_decimal::Decimal;

use super::turns;
use super::usage;
use super::{LiveCostRecorder, VertexAiLiveError};

// Each turn is priced on its own usage and grounding; the fixed margin is a flat per-request fee.
pub(crate) fn session_cost(
    messages: &[Json],
    model: &str,
    logging_obj: &StreamLoggingObject,
    recorder: &dyn LiveCostRecorder,
) -> Result<Option<Decimal>, VertexAiLiveError> {
    let mut priced = Vec::new();
    for turn in turns::turns(messages) {
        let found = usage::session_usage(turn)?
            .and_then(|turn_usage| record_turn(logging_obj, recorder, model, &turn_usage));
        priced.push(found);
    }
    let mut session_turns = Vec::with_capacity(priced.len());
    for turn in priced {
        let Some(found) = turn else {
            return Ok(None);
        };
        session_turns.push(found);
    }
    if session_turns.is_empty() {
        return Ok(None);
    }
    merge(logging_obj, &session_turns)
}

fn record_turn(
    logging_obj: &StreamLoggingObject,
    recorder: &dyn LiveCostRecorder,
    model: &str,
    usage: &Usage,
) -> Option<(Decimal, CostBreakdown)> {
    let mut captured: Option<(Option<Decimal>, Option<CostBreakdown>)> = None;
    logging_obj.edit(&mut |state| {
        let cost = recorder.response_cost(
            state,
            RecordInput {
                response: RecordResponse::Typed {
                    response: TypedResponse {
                        kind: ResponseKind::Chat,
                        model: Some(model),
                        usage: BillingUsage::Chat(usage),
                        service_tier: None,
                        hidden_params: None,
                    },
                    background: false,
                },
                cache_hit: None,
                litellm_model_name: Some(model),
                router_model_id: None,
            },
        );
        captured = Some((cost, state.cost_breakdown.clone()));
    });
    let (cost, breakdown) = captured?;
    Some((cost?, breakdown?))
}

fn merge(
    logging_obj: &StreamLoggingObject,
    priced: &[(Decimal, CostBreakdown)],
) -> Result<Option<Decimal>, VertexAiLiveError> {
    let Some(totals) = session_totals(priced)? else {
        return Ok(None);
    };
    let input = merged_input(&totals)?;
    logging_obj.edit(&mut |state| store_cost_breakdown(Some(state), &input));
    Ok(Some(totals.total_cost))
}

struct SessionTotals<'priced> {
    total_cost: Decimal,
    breakdowns: Vec<&'priced CostBreakdown>,
    first: &'priced CostBreakdown,
    duplicated_margin: Decimal,
}

fn session_totals(
    priced: &[(Decimal, CostBreakdown)],
) -> Result<Option<SessionTotals<'_>>, VertexAiLiveError> {
    let mut breakdowns = Vec::with_capacity(priced.len());
    let mut total_cost = Decimal::ZERO;
    for (cost, breakdown) in priced {
        total_cost = total_cost
            .checked_add(*cost)
            .ok_or(VertexAiLiveError::CostOverflow)?;
        breakdowns.push(breakdown);
    }
    let Some(first) = breakdowns.first().copied() else {
        return Ok(None);
    };
    let fixed_margin = first.margin_fixed_amount.unwrap_or(Decimal::ZERO);
    let turns = u32::try_from(priced.len()).map_err(|_error| VertexAiLiveError::CostOverflow)?;
    let duplicated_margin = fixed_margin
        .checked_mul(Decimal::from(turns.saturating_sub(1)))
        .ok_or(VertexAiLiveError::CostOverflow)?;
    let net_cost = total_cost
        .checked_sub(duplicated_margin)
        .ok_or(VertexAiLiveError::CostOverflow)?;
    Ok(Some(SessionTotals {
        total_cost: net_cost,
        breakdowns,
        first,
        duplicated_margin,
    }))
}

fn merged_input(totals: &SessionTotals<'_>) -> Result<CostBreakdownInput, VertexAiLiveError> {
    let margin_total_amount = match summed(&totals.breakdowns, SummedField::MarginTotal)? {
        Some(sum) => Some(
            sum.checked_sub(totals.duplicated_margin)
                .ok_or(VertexAiLiveError::CostOverflow)?,
        ),
        None => None,
    };
    let first = totals.first;
    Ok(CostBreakdownInput {
        input_cost: summed(&totals.breakdowns, SummedField::Input)?.unwrap_or(Decimal::ZERO),
        output_cost: summed(&totals.breakdowns, SummedField::Output)?.unwrap_or(Decimal::ZERO),
        total_cost: totals.total_cost,
        tool_usage_cost: summed(&totals.breakdowns, SummedField::ToolUsage)?
            .unwrap_or(Decimal::ZERO),
        additional_costs: None,
        original_cost: summed(&totals.breakdowns, SummedField::Original)?,
        discount_percent: first.discount_percent,
        discount_amount: summed(&totals.breakdowns, SummedField::Discount)?,
        margin_percent: first.margin_percent,
        margin_fixed_amount: first.margin_fixed_amount,
        margin_total_amount,
        cache_read_cost: summed(&totals.breakdowns, SummedField::CacheRead)?,
        cache_creation_cost: summed(&totals.breakdowns, SummedField::CacheCreation)?,
        reasoning_cost: summed(&totals.breakdowns, SummedField::Reasoning)?,
        service_tier: first.service_tier.clone(),
        data_residency: first.data_residency.clone(),
        vertex_location: first.vertex_location.clone(),
        billed_token_rates: None,
    })
}

#[derive(Clone, Copy)]
enum SummedField {
    Input,
    Output,
    ToolUsage,
    CacheRead,
    CacheCreation,
    Reasoning,
    Original,
    Discount,
    MarginTotal,
}

impl SummedField {
    const fn value(self, breakdown: &CostBreakdown) -> Option<Decimal> {
        match self {
            Self::Input => breakdown.input_cost,
            Self::Output => breakdown.output_cost,
            Self::ToolUsage => breakdown.tool_usage_cost,
            Self::CacheRead => breakdown.cache_read_cost,
            Self::CacheCreation => breakdown.cache_creation_cost,
            Self::Reasoning => breakdown.reasoning_cost,
            Self::Original => breakdown.original_cost,
            Self::Discount => breakdown.discount_amount,
            Self::MarginTotal => breakdown.margin_total_amount,
        }
    }
}

fn summed(
    breakdowns: &[&CostBreakdown],
    field: SummedField,
) -> Result<Option<Decimal>, VertexAiLiveError> {
    let mut total: Option<Decimal> = None;
    for breakdown in breakdowns {
        let Some(value) = field.value(breakdown) else {
            continue;
        };
        total = Some(match total {
            Some(sum) => sum
                .checked_add(value)
                .ok_or(VertexAiLiveError::CostOverflow)?,
            None => value,
        });
    }
    Ok(total)
}
