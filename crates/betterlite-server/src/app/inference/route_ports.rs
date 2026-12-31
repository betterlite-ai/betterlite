pub(crate) mod responses;
pub(crate) mod router_rerank;
mod tests;
pub(crate) mod vector_store;

use std::sync::{Arc, Weak};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_error::error::message::set_class_message;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_router_ports::router_caches::attempts::{AttemptLeg, DeploymentCallbacks};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;
use betterlite_tokenizer::count::runtime::runtime_counter;
use tokio::sync::OnceCell;

use crate::api::rerank_routes::RerankRouter as _;
use crate::api::rerank_routes::cached::{hit_response, store_rerank};
use crate::api::rerank_routes::direct::DirectRerank;
use crate::api::rerank_routes::handler::rerank_args;
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::step::FormedCall;
use crate::app::inference::response_cache::{CacheStepSlot, Found, cache_step};
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::inference::router_completion::assemble::attempt_mantle;
use crate::app::inference::router_completion::{RouterPortError, RouterSeam};
use crate::messages_call::MessagesCallError;
use crate::proxy_router::handle::RouterHandle;
use crate::spend::estimates::counter::TokenizerCounter;
use crate::state::ServerState;

const ARERANK: &str = "arerank";
const HIDDEN_PARAMS: &str = "_hidden_params";

// The router must see the deployment's cooldown before it picks a retry.
struct RerankExecutor {
    callbacks: DeploymentCallbacks,
}

struct RerankTarget {
    direct: DirectRerank,
    metadata: AttemptMetadata,
    clock: Arc<dyn WrapperClock>,
    cache: CacheStepSlot,
    // held weakly, as the router's access and budget checks hold it, so the router keeps no cycle
    server: Weak<ServerState>,
}

pub(crate) fn rerank_executor(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
) -> Result<(String, Arc<dyn GenericCallExecutor>), RouterCallsError> {
    let runtime = seam.runtime.ok_or(RouterPortError::MissingTokenLimits)?;
    let start = Instant::now();
    let clock: Arc<dyn WrapperClock> = Arc::new(SdkRuntime { start });
    let callbacks = DeploymentCallbacks {
        inner: Arc::new(RerankTarget {
            direct: DirectRerank::from_server(state),
            metadata: router_metadata(state)?,
            clock: Arc::clone(&clock),
            cache: Arc::new(OnceCell::new()),
            server: Arc::downgrade(state),
        }),
        source: Arc::<RouterHandle>::clone(&seam.router),
        cooldowns: Arc::clone(&runtime.cooldowns),
        counters: Arc::clone(&runtime.counters),
        clock,
        leg: AttemptLeg::Async,
    };
    Ok((
        callbacks.name().to_owned(),
        Arc::new(RerankExecutor { callbacks }),
    ))
}

// the update_response_metadata step a router executor runs, over the server's cost service and its own token counter
pub(crate) fn router_metadata(
    state: &Arc<ServerState>,
) -> Result<AttemptMetadata, RouterCallsError> {
    let client = Arc::new(state.shared.client.clone());
    let snapshot = state.shared.model_cost.load();
    let counter = runtime_counter(&state.config, &client, &snapshot.catalog)
        .map_err(|source| RouterPortError::Counter(Box::new(source)))?;
    Ok(AttemptMetadata {
        service: state.cost_service.service.as_ref().ok().map(Arc::clone),
        counter: Arc::new(TokenizerCounter {
            counter: Arc::new(counter),
        }),
        detailed_timing: state.config.sections.detailed_timing.enabled,
        vertex: state.config.sections.vertex_credential_sources.clone(),
        mantle: attempt_mantle(state),
    })
}

#[async_trait]
impl GenericCallExecutor for RerankExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let result = self
            .callbacks
            .call(request.args, request.logging.as_ref())
            .await
            .map_err(|error| GenericError::from(error.class))?;
        let CallOutcome::Response(body) = result else {
            return Err(GenericError::from(plain_error(
                "the rerank call returned a stream",
            )));
        };
        Ok(GenericOutcome::Json(body))
    }
}

#[async_trait]
impl CallTarget for RerankTarget {
    fn name(&self) -> &'static str {
        ARERANK
    }

    async fn call(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        let start = self.clock.now();
        let mut attempt = self.cache_attempt(&request, logging).await;
        if let Some(lookup) = attempt.as_mut()
            && let Found::Hit { answer, cache_key } = lookup.found().await
            && let Some(response) = hit_response(answer, cache_key)
        {
            // wrapper_async returns a hit before update_response_metadata
            return answer_body(&response).map(CallOutcome::Response);
        }
        let args = rerank_args(&request)
            .map_err(|error| CallError::from(plain_error(&error.to_string())))?;
        let model = args.model.clone();
        let response = self.direct.arerank(args).await.map_err(|exception| {
            // LiteLLM's router re-raises the SDK's exception object, so its message rides on the class
            let mut class = exception.class;
            set_class_message(&mut class, exception.message);
            CallError::from(class)
        })?;
        store_rerank(attempt.as_deref(), &response);
        let mut body = answer_body(&response)?;
        let update = MetadataUpdate {
            logging,
            call_type: ARERANK,
            model: Some(model.as_str()),
            request: &request,
            times: CallTimes {
                start,
                end: self.clock.now(),
            },
            answer: None,
        };
        update_answer(&self.metadata, &mut body, update).await;
        Ok(CallOutcome::Response(body))
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.call(request, logging).await
    }
}

impl RerankTarget {
    // the client decorator around the litellm.arerank Router._arerank calls keys it on the kwargs the router formed
    async fn cache_attempt(
        &self,
        request: &RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Option<Box<CacheAttempt>> {
        let server = self.server.upgrade()?;
        let step = cache_step(&self.cache, &server).await?;
        step.begin_formed(FormedCall {
            call_type: CachingSupportedCallType::Arerank,
            args: request,
            logging: logging.map(|log| Arc::clone(&log.state)),
        })
    }
}

// the record as the provider code built it, its hidden params where update_answer lifts them out
fn answer_body(response: &RerankResponse) -> Result<Json, CallError> {
    let mut fields: JsonObject = serde_json::to_value(response)
        .and_then(serde_json::from_value)
        .map_err(|error| CallError::from(plain_error(&error.to_string())))?;
    let hidden: JsonObject = response.hidden_params.clone().into_iter().collect();
    fields.insert(String::from(HIDDEN_PARAMS), Json::Object(hidden));
    Ok(Json::Object(fields))
}

// LiteLLM raises PermissionDeniedError with an empty provider for a fully blocked model.
fn blocked_model(model: Option<&str>) -> ErrorClass {
    let message = MessagesCallError::Blocked.to_string();
    let details = ResponseDetails::for_provider(message, model.map(str::to_owned), "");
    ErrorClass::PermissionDenied(Box::new(details))
}
