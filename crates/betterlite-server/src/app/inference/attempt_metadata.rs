use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use betterlite_bedrock::mantle_inputs::records::MantleGlobals;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_core::cost::prepare::BillingTokenCounter;
use betterlite_core::cost::recording::CostCalculation as _;
use betterlite_core::cost::recording::identity::unbilled_call;
use betterlite_core::cost::recording::view::background;
use betterlite_logging::logging_state::events::set_response_timing_metrics;
use betterlite_models::call_helpers::response_metadata::{
    PhaseTiming, RESPONSE_MS, ResponseStamp, ResponseTiming, epoch_seconds, reprocessed_headers,
    response_timing_metrics, stamp_response_metadata,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, ResponseMetadataUpdater};
use serde_json::Number;

use self::logged::Logged;
use self::priced::{Priced, Regions, model_info_id};
use crate::cost_service::CostService;
use crate::cost_service::calculation::ServiceCost;

mod logged;
mod priced;
pub(crate) mod tests;

// update_response_metadata for a router attempt; the service is None when the cost slot holds an error
pub struct AttemptMetadata {
    pub service: Option<Arc<CostService<ProviderFormulas>>>,
    pub counter: Arc<dyn BillingTokenCounter>,
    pub detailed_timing: bool,
    // the default Vertex location and the Mantle globals a priced answer's regions fall back to
    pub vertex: VertexSettings,
    pub mantle: MantleGlobals,
}

#[async_trait]
impl ResponseMetadataUpdater for AttemptMetadata {
    async fn update(&self, hidden: Option<&mut JsonObject>, update: MetadataUpdate<'_>) {
        let logged = update.logging.map_or_else(
            || Logged::from_request(update.request),
            |handle| {
                Logged::from_state(&handle.state.lock().unwrap_or_else(PoisonError::into_inner))
            },
        );
        let [start, end] = epoch_seconds([update.times.start, update.times.end]);
        let window = ResponseTiming {
            start,
            end,
            received_at: logged.received_at,
            cache_read_ms: logged.cache_read_ms,
            llm_api_duration_ms: logged.llm_api_ms,
            windows: logged.windows.as_ref(),
        };
        let Some(map) = hidden else {
            if let Some(handle) = update.logging {
                let timing = response_timing_metrics(&window);
                let mut state = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
                set_response_timing_metrics(&mut state, timing);
            }
            return;
        };
        self.stamp(map, &update, &logged, window).await;
    }
}

impl AttemptMetadata {
    // set_timing_metrics then set_hidden_params over the answer's map
    async fn stamp(
        &self,
        hidden: &mut JsonObject,
        update: &MetadataUpdate<'_>,
        logged: &Logged,
        window: ResponseTiming<'_>,
    ) {
        // the map's own _response_ms is the provider call's time, read before the window total replaces it
        let provider_ms = logged
            .llm_api_ms
            .or_else(|| number(hidden.get(RESPONSE_MS)));
        let timing = response_timing_metrics(&ResponseTiming {
            llm_api_duration_ms: provider_ms,
            ..window
        });
        let phases = provider_ms
            .filter(|_| self.detailed_timing)
            .map(|llm_api_ms| PhaseTiming {
                llm_api_ms,
                window_start: logged.received_at.unwrap_or(window.start),
                message_copy_ms: logged.message_copy_ms,
                api_call_start: logged.api_call_start,
            });
        let response_cost = self.response_cost(hidden, update, logged.cache_hit).await;
        let stamp = ResponseStamp {
            timing,
            callback_duration_ms: logged.callback_ms,
            phases,
            call_id: logged.call_id.as_deref(),
            api_base: None,
            model_id: None,
            response_cost,
            additional_headers: Some(reprocessed_headers(hidden)),
            model_name: update.model,
        };
        stamp_response_metadata(hidden, stamp);
    }

    // _response_cost_calculator: a cache hit or an unbilled call is free, a stamped cost wins, else the service prices the answer
    async fn response_cost(
        &self,
        hidden: &JsonObject,
        update: &MetadataUpdate<'_>,
        cache_hit: bool,
    ) -> Json {
        let in_background = update.answer.is_some_and(background);
        if cache_hit || unbilled_call(update.call_type, update.request, in_background) {
            return Number::from_f64(0.0_f64).map_or(Json::Null, Json::Number);
        }
        if let Some(stamped) = hidden
            .get("response_cost")
            .filter(|cost| **cost != Json::Null)
        {
            return stamped.clone();
        }
        let Some(service) = self.service.as_deref() else {
            return Json::Null;
        };
        self.priced_cost(service, hidden, update).await
    }

    async fn priced_cost(
        &self,
        service: &CostService<ProviderFormulas>,
        hidden: &JsonObject,
        update: &MetadataUpdate<'_>,
    ) -> Json {
        // a stream seed has no body, and completion_cost reads its CustomStreamWrapper as an answer without usage
        let unread = Json::Object(JsonObject::new());
        let answer = update.answer.unwrap_or(&unread);
        let router_model_id =
            model_info_id(update.request).or_else(|| text(hidden.get("model_id")));
        let regions = Regions {
            service,
            vertex: &self.vertex,
            mantle: &self.mantle,
        };
        let priced = match Priced::read(answer, hidden, update, &regions) {
            Ok(priced) => priced,
            Err(error) => {
                tracing::debug!(%error, "the answer's cost request could not be read");
                return Json::Null;
            }
        };
        let request = priced.request(answer, update, router_model_id);
        let calculator = ServiceCost {
            service,
            counter: self.counter.as_ref(),
        };
        // _response_cost_calculator answers None when it cannot price
        match calculator.calculate(&request).await {
            Ok(charged) => decimal_json(charged.amount),
            Err(error) => {
                tracing::debug!(%error, "the answer could not be priced");
                Json::Null
            }
        }
    }
}

fn number(value: Option<&Json>) -> Option<f64> {
    match value {
        Some(Json::Number(found)) => found.as_f64(),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

fn text(value: Option<&Json>) -> Option<&str> {
    match value {
        Some(Json::Text(found)) => Some(found),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}
