use std::sync::{Arc, PoisonError};

use betterlite_core::api::rerank_provider_plan::plan::RerankException;
use betterlite_logging::datadog_llm_obs::values::as_text;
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

use super::{ARERANK, DirectRerank, HIDDEN_PARAMS, answer_body, logging_failure};
use crate::api::rerank_routes::cached::{hit_response, resolved, stamp_deployment};
use crate::app::inference::attempt_logging::own_call::{OwnCall, OwnRoute};
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::response_cache::Found;
use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::route_ports::router_metadata;

const PROVIDER: &str = "custom_llm_provider";

pub(super) struct Opened<'call> {
    metadata: &'call AttemptMetadata,
    pub(super) own: OwnCall,
    model: &'call str,
    request: &'call RequestMap,
    start: DateTime<FixedOffset>,
    replayed: Option<String>,
}

impl DirectRerank {
    // function_setup raises before the provider call when it cannot build the object, and so does the metadata step's token counter
    pub(super) async fn opened<'call>(
        &'call self,
        model: &'call str,
        request: &'call RequestMap,
    ) -> Result<(Opened<'call>, LoggingState), RerankException> {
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
        let call = Opened {
            metadata,
            own,
            model,
            request,
            start,
            replayed: None,
        };
        Ok((call, state))
    }

    pub(super) async fn served(
        &self,
        call: Opened<'_>,
        handle: LoggingHandle,
        response: &mut RerankResponse,
        handed: Option<&LoggingHandle>,
    ) -> Result<(), RerankException> {
        let end = self.clock.now();
        let stamped = call.replayed.as_deref().unwrap_or(call.model);
        let named = ["api_base", "base_url"].map(|key| call.request.get(key).and_then(as_text));
        let live = if named == [None, None] {
            let found = resolved(&self.tables, stamped, call.request).await;
            found.and_then(|identity| identity.api_base)
        } else {
            None
        };
        stamp_deployment(response, &self.api_base, stamped, call.request, live);
        let update = MetadataUpdate {
            logging: Some(handed.unwrap_or(&handle)),
            call_type: ARERANK,
            model: Some(stamped),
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
        call.own
            .logging
            .served(&handle, SuccessResult::Typed(body), end);
        Ok(())
    }

    pub(super) async fn looked_up(
        &self,
        lookup: &mut CacheAttempt,
        lent: &LoggingHandle,
        call: &mut Opened<'_>,
    ) -> Option<RerankResponse> {
        lookup.logging = Some(Arc::clone(&lent.state));
        let found = lookup.found().await;
        lookup.logging = None;
        let Found::Hit { answer, cache_key } = found else {
            return None;
        };
        let mut response = hit_response(answer, cache_key)?;
        if let Some(identity) = resolved(&self.tables, call.model, call.request).await {
            let slug = identity.provider.slug().to_owned();
            let mut state = lent.state.lock().unwrap_or_else(PoisonError::into_inner);
            let text = Json::Text(slug.clone());
            state
                .litellm_params
                .insert(PROVIDER.to_owned(), text.clone());
            let params = Json::Object(state.litellm_params.clone());
            let details = &mut state.model_call_details;
            details.insert(PROVIDER.to_owned(), text);
            details.insert("litellm_params".to_owned(), params);
            details.insert("model".to_owned(), Json::Text(identity.model.clone()));
            state.custom_llm_provider = Some(slug);
            state.model.clone_from(&identity.model);
            drop(state);
            call.replayed = Some(identity.model);
        }
        // the caching handler marks the hit before update_response_metadata, and the replay's read time is no provider call
        let hidden = &mut response.hidden_params;
        hidden.insert("cache_hit".to_owned(), Json::Bool(true));
        hidden.remove("_response_ms");
        Some(response)
    }
}
