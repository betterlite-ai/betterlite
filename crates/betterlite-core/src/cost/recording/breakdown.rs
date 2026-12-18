use betterlite_logging::cost_breakdown::{CostBreakdownInput, CostBreakdownTarget};
use betterlite_logging::fields::timestamps::Moment;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use chrono::DateTime;
use rust_decimal::Decimal;
use std::convert::Infallible;

use super::CostRequest;
use super::identity::{self, BillingIdentity};
use crate::cost::context::response_time::ResponseTiming;
use crate::cost::prepare::ResponseView;
use crate::cost::special::request::LoggingView;
use crate::cost::usage::ResponseKind;

pub struct CalculatedCost {
    pub amount: Decimal,
    pub breakdown: Option<CostBreakdownInput>,
}

#[derive(Default)]
pub struct Capture {
    pub breakdown: Option<CostBreakdownInput>,
}

impl CostBreakdownTarget for Capture {
    type Failure = Infallible;

    fn set_cost_breakdown(&mut self, input: &CostBreakdownInput) -> Result<(), Infallible> {
        self.breakdown = Some(CostBreakdownInput {
            input_cost: input.input_cost,
            output_cost: input.output_cost,
            total_cost: input.total_cost,
            tool_usage_cost: input.tool_usage_cost,
            additional_costs: input.additional_costs.clone(),
            original_cost: input.original_cost,
            discount_percent: input.discount_percent,
            discount_amount: input.discount_amount,
            margin_percent: input.margin_percent,
            margin_fixed_amount: input.margin_fixed_amount,
            margin_total_amount: input.margin_total_amount,
            cache_read_cost: input.cache_read_cost,
            cache_creation_cost: input.cache_creation_cost,
            reasoning_cost: input.reasoning_cost,
            service_tier: input.service_tier.clone(),
            data_residency: input.data_residency.clone(),
            vertex_location: input.vertex_location.clone(),
            billed_token_rates: input.billed_token_rates,
        });
        Ok(())
    }
}

pub(super) struct Times {
    start: Moment,
    end: Option<Moment>,
}

impl Times {
    pub(super) fn read(log: &LoggingState) -> Self {
        let logged = |field: &str| {
            let value = log.model_call_details.get(field)?;
            if let Json::Text(text) = value {
                return DateTime::parse_from_rfc3339(text)
                    .ok()
                    .map(Moment::DateTime);
            }
            identity::amount(value).map(Moment::Float)
        };
        Self {
            start: logged("start_time").unwrap_or(Moment::DateTime(log.start_time)),
            end: logged("end_time"),
        }
    }
}

pub(super) fn cost_request<'request>(
    billing: &'request BillingIdentity,
    log: &'request LoggingState,
    view: &'request ResponseView<'request>,
    body: Option<&'request Json>,
    times: &'request Times,
) -> CostRequest<'request> {
    let timing = ResponseTiming {
        start_time: Some(&times.start),
        end_time: times.end.as_ref(),
        now: times.end.as_ref().unwrap_or(&times.start),
    };
    let logging = LoggingView {
        model: Some(&log.model),
        params: Some(&log.litellm_params),
        timing: Some(timing),
    };
    let response = if body.is_some()
        && matches!(view, ResponseView::Typed(answer) if answer.kind == ResponseKind::Speech)
    {
        &ResponseView::Other
    } else {
        view
    };
    CostRequest {
        model: &billing.model,
        cache_hit: billing.cache_hit,
        custom_llm_provider: billing.custom_llm_provider.as_deref(),
        base_model: billing.base_model.as_deref(),
        call_type: &log.call_type,
        optional_params: &log.optional_params,
        custom_pricing: billing.custom_pricing,
        prompt: &billing.prompt,
        standard_built_in_tools_params: &log.standard_built_in_tools_params,
        router_model_id: billing.router_model_id.as_deref(),
        data_residency: billing.data_residency.as_deref(),
        vertex_location: billing.vertex_location.as_deref(),
        region_name: billing.region_name.as_deref(),
        response,
        body,
        logging,
    }
}
