use betterlite_logging::cost_breakdown::{CostBreakdownInput, CostBreakdownTarget};
use betterlite_logging::fields::timestamps::Moment;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use chrono::DateTime;
use rust_decimal::Decimal;
use std::convert::Infallible;

use super::identity;
use crate::cost::context::response_time::ResponseTiming;
use crate::cost::special::request::LoggingView;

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

    pub(super) fn logging<'log>(&'log self, log: &'log LoggingState) -> LoggingView<'log> {
        let timing = ResponseTiming {
            start_time: Some(&self.start),
            end_time: self.end.as_ref(),
            now: self.end.as_ref().unwrap_or(&self.start),
        };
        LoggingView {
            model: Some(&log.model),
            params: Some(&log.litellm_params),
            timing: Some(timing),
        }
    }
}
