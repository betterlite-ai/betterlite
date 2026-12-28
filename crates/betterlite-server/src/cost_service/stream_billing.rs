use std::{sync::PoisonError, time::SystemTime};

use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::caching::hit_callbacks::context::CACHING_DETAILS;
use betterlite_core::cost::context::response_time::ResponseTiming;
use betterlite_core::cost::context::storage::store_cost_breakdown;
use betterlite_core::cost::prepare::{ResponseView, TypedResponse};
use betterlite_core::cost::recording::breakdown::CalculatedCost;
use betterlite_core::cost::usage::{BillingUsage, ResponseKind};
use betterlite_core::routes::CallType;
use betterlite_logging::fields::timestamps::Moment;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_streaming::streamed_response_assembly::cost::{
    CostError, CostInput, StreamLogging, XAI_PROVIDER, stamp_usage_cost,
};
use betterlite_streaming::streamed_response_assembly::response::ChatResponse;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;

use super::deployment::{CUSTOM_LLM_PROVIDER, CostInputs, calculate, cost_request};
use crate::app::inference::chat_stream::assembly::StreamBilling;

impl StreamBilling {
    pub(crate) async fn cost(
        &self,
        reply: &ChatResponse,
        usage: &JsonObject,
        ended: SystemTime,
    ) -> Option<CalculatedCost> {
        let (server, slot, params, _) = self.pricing.as_ref()?;
        let deployment = server.executor.deployments.get(*slot)?;
        let hidden = &self.hidden;
        let provider = text(hidden, CUSTOM_LLM_PROVIDER);
        if let Some(reported) = reply.usage.cost.filter(|_| provider != Some(XAI_PROVIDER)) {
            return Some(CalculatedCost {
                amount: reported,
                breakdown: None,
            });
        }
        let view = ResponseView::Typed(TypedResponse {
            kind: ResponseKind::Chat,
            model: Some(&reply.model),
            usage: BillingUsage::Mapping(usage),
            service_tier: reply.service_tier.as_deref(),
            hidden_params: Some(hidden),
        });
        let inputs = CostInputs::new(params.clone(), transcode(reply).ok()?, view);
        let empty = JsonObject::new();
        let mut bill = cost_request(deployment, hidden, &inputs, &empty, CallType::Acompletion);
        let start = Moment::DateTime(DateTime::<Utc>::from(self.started).fixed_offset());
        let end = Moment::DateTime(DateTime::<Utc>::from(ended).fixed_offset());
        bill.logging.timing = Some(ResponseTiming {
            start_time: Some(&start),
            end_time: Some(&end),
            now: &end,
        });
        Box::pin(calculate(server, *slot, bill)).await
    }

    pub(crate) fn record_charge(&self, charge: Option<&CalculatedCost>) -> Decimal {
        let price = charge.map(|cost| cost.amount);
        let Some(logged) = &self.logging.logged else {
            return price.unwrap_or_default();
        };
        let mut state = logged.state.lock().unwrap_or_else(PoisonError::into_inner);
        let details = &mut state.model_call_details;
        let cached = matches!(details.get("cache_hit"), Some(Json::Bool(true)))
            || matches!(
                details.get(CACHING_DETAILS),
                Some(Json::Object(cache)) if matches!(cache.get("cache_hit"), Some(Json::Bool(true)))
            );
        let spend = if cached { Some(Decimal::ZERO) } else { price };
        if let Some(amount) = spend {
            details.insert("response_cost".to_owned(), decimal_json(amount));
        }
        if !cached && let Some(input) = charge.and_then(|cost| cost.breakdown.as_ref()) {
            store_cost_breakdown(Some(&mut *state), input);
        }
        spend.unwrap_or_default()
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Charge<'call>(pub(crate) &'call str, pub(crate) Decimal);
impl Charge<'_> {
    pub(crate) fn for_usage(self, reply: &ChatResponse) -> Option<Decimal> {
        let input = CostInput {
            model: &reply.model,
            usage: &reply.usage,
            hidden_params: &reply.hidden_params,
        };
        stamp_usage_cost(&input, Some(&self)).ok()?
    }
}
impl StreamLogging for Charge<'_> {
    fn provider(&self) -> Option<&str> {
        Some(self.0)
    }

    fn response_cost(&self, _input: &CostInput<'_>) -> Result<Option<Decimal>, CostError> {
        Ok(Some(self.1))
    }
}
