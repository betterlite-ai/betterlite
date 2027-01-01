use std::sync::Arc;

use betterlite_core::api::rerank_provider_plan::plan::RerankException;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::CallTimes;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use chrono::{DateTime, FixedOffset};
use serde_json::Number;

use super::{ARERANK, DirectRerank, HIDDEN_PARAMS, answer_body, logging_failure};
use crate::app::inference::attempt_logging::own_call::{OwnCall, OwnRoute};
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::own_call_logging::OwnCallLogging;
use crate::app::inference::route_ports::router_metadata;

// the call's own object and the metadata step, opened before the provider or the cache answers
pub(super) struct Opened<'call> {
    metadata: &'call AttemptMetadata,
    pub(super) own: OwnCall,
    pub(super) state: LoggingState,
    model: &'call str,
    request: &'call RequestMap,
    start: DateTime<FixedOffset>,
}

impl DirectRerank {
    // the caching handler logs a hit on the call's own object, and update_response_metadata prices a hit at nothing
    pub(crate) async fn served_hit(
        &self,
        model: &str,
        request: &RequestMap,
        response: &mut RerankResponse,
        lookup: Option<&LoggingHandle>,
    ) -> Result<(), RerankException> {
        let call = self.opened(model, request).await?;
        let hidden = &mut response.hidden_params;
        hidden.insert("cache_hit".to_owned(), Json::Bool(true));
        let free = Number::from_f64(0.0_f64).map_or(Json::Null, Json::Number);
        hidden.insert("response_cost".to_owned(), free);
        self.served(call, response, lookup).await
    }

    // function_setup raises before the provider call when it cannot build the object, and so does the metadata step's token counter
    pub(super) async fn opened<'call>(
        &'call self,
        model: &'call str,
        request: &'call RequestMap,
    ) -> Result<Opened<'call>, RerankException> {
        let start = self.clock.now();
        let built = self
            .metadata
            .get_or_try_init(|| async { router_metadata(&self.server) });
        let metadata = built
            .await
            .map_err(|error| logging_failure(model, &error))?;
        let server = Arc::downgrade(&self.server);
        let opened = OwnCall::open(&self.own, &server, request, OwnRoute::Rerank, start).await;
        let (own, state) = opened.map_err(|error| logging_failure(model, &error))?;
        Ok(Opened {
            metadata,
            own,
            state,
            model,
            request,
            start,
        })
    }

    // update_response_metadata, then the success exit over the body it stamped; the record keeps the stamps for the route's headers
    pub(super) async fn served(
        &self,
        call: Opened<'_>,
        response: &mut RerankResponse,
        lookup: Option<&LoggingHandle>,
    ) -> Result<(), RerankException> {
        let end = self.clock.now();
        let update = MetadataUpdate {
            logging: lookup,
            call_type: ARERANK,
            model: Some(call.model),
            request: call.request,
            times: CallTimes {
                start: call.start,
                end,
            },
            answer: None,
        };
        let failed = |error: CallError| logging_failure(call.model, &error);
        let mut body = answer_body(response).map_err(failed)?;
        update_answer(call.metadata, &mut body, update).await;
        if let Json::Object(fields) = &body
            && let Some(Json::Object(hidden)) = fields.get(HIDDEN_PARAMS)
        {
            response.hidden_params = hidden.clone().into_iter().collect();
        }
        let handle = OwnCallLogging::handle(call.state);
        call.own
            .logging
            .served(&handle, SuccessResult::Typed(body), end);
        Ok(())
    }
}
