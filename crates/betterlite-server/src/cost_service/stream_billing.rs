use std::sync::PoisonError;
use std::time::SystemTime;

use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::caching::hit_callbacks::context::CACHING_DETAILS;
use betterlite_core::cost::context::response_time::ResponseTiming;
use betterlite_core::cost::context::storage::store_cost_breakdown;
use betterlite_core::cost::prepare::{ResponseView, TypedResponse};
use betterlite_core::cost::usage::{BillingUsage, ResponseKind};
use betterlite_core::routes::CallType;
use betterlite_logging::cost_breakdown::CostBreakdownInput;
use betterlite_logging::fields::timestamps::Moment;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_provider::provider::Provider;
use betterlite_streaming::streamed_response_assembly::cost::{
    CostError, CostInput, StreamLogging, XAI_PROVIDER, stamp_usage_cost,
};
use betterlite_streaming::streamed_response_assembly::response::ChatResponse;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;

use super::deployment::{CostInputs, calculate, cost_request};
use crate::app::inference::chat_stream::assembly::StreamBilling;

pub(crate) type StreamPrice<'call> = (Charge<'call>, Option<CostBreakdownInput>);

impl StreamBilling {
    pub(crate) async fn cost(
        &self,
        reply: &ChatResponse,
        usage: &JsonObject,
        ended: SystemTime,
    ) -> Option<StreamPrice<'_>> {
        let (server, slot, params, _) = self.pricing.as_ref()?;
        let deployment = server.executor.deployments.get(*slot)?;
        let provider = Provider::slug(deployment);
        if let Some(reported) = reply.usage.cost.filter(|_| provider != XAI_PROVIDER) {
            return Some((Charge(provider, reported), None));
        }
        let view = ResponseView::Typed(TypedResponse {
            kind: ResponseKind::Chat,
            model: Some(&reply.model),
            usage: BillingUsage::Mapping(usage),
            service_tier: reply.service_tier.as_deref(),
            hidden_params: Some(&self.hidden),
        });
        let inputs = CostInputs::new(params.clone(), transcode(reply).ok()?, view);
        let empty = JsonObject::new();
        let kind = CallType::Acompletion;
        let mut bill = cost_request(deployment, &self.hidden, &inputs, &empty, kind);
        bill.custom_llm_provider = Some(provider);
        let start = Moment::DateTime(DateTime::<Utc>::from(self.started).fixed_offset());
        let end = Moment::DateTime(DateTime::<Utc>::from(ended).fixed_offset());
        bill.logging.timing = Some(ResponseTiming {
            start_time: Some(&start),
            end_time: Some(&end),
            now: &end,
        });
        let cost = Box::pin(calculate(server, *slot, bill)).await?;
        Some((Charge(provider, cost.amount), cost.breakdown))
    }

    pub(crate) fn record_charge(&self, charge: Option<&StreamPrice<'_>>) -> Decimal {
        let price = charge.map(|(total, _)| total.1);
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
        if !cached && let Some((_, Some(input))) = charge {
            store_cost_breakdown(Some(&mut *state), input);
        }
        spend.unwrap_or_default()
    }
}

// The builder's stamping port is synchronous, so await the shared calculator before invoking it.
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
