pub(crate) mod responses;
pub(crate) mod router_rerank;
mod tests;
pub(crate) mod vector_store;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_core::api::rerank_call::AsyncRerankArgs;
use betterlite_core::api::rerank_provider_plan::plan::RerankException;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_error::error::message::set_class_message;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::CatalogTables;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_provider::api::rerank_operations::logging::logging_state;
use betterlite_router_ports::completion_ports::api_base::RuntimeApiBase;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_tokenizer::count::runtime::runtime_counter;

use crate::api::rerank_routes::RerankRouter as _;
use crate::api::rerank_routes::cached::{hit_response, stamp_routed_hit, store_rerank};
use crate::api::rerank_routes::direct::{DirectRerank, HIDDEN_PARAMS, answer_body};
use crate::api::rerank_routes::handler::rerank_args;
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::step::{FormedCall, ResponseCacheStep};
use crate::app::inference::response_cache::{CacheStepSlot, Found};
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::inference::router_completion::assemble::attempt_mantle;
use crate::app::inference::router_completion::{RouterPortError, RouterSeam};
use crate::messages_call::MessagesCallError;
use crate::spend::estimates::counter::TokenizerCounter;
use crate::state::ServerState;

const ARERANK: &str = "arerank";

// DirectRerank's own logging object drives the router's deployment callbacks, so the cooldown lands before the router picks a retry
struct RerankExecutor {
    target: RerankTarget,
}

struct RerankTarget {
    direct: DirectRerank,
    cache: CacheStepSlot,
    // get_api_base over the formed kwargs, the api_base set_hidden_params writes on a cache hit
    api_base: RuntimeApiBase,
}

pub(crate) fn rerank_executor(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
) -> Result<(String, Arc<dyn GenericCallExecutor>), RouterCallsError> {
    if seam.runtime.is_none() {
        return Err(RouterCallsError::from(RouterPortError::MissingTokenLimits));
    }
    let target = rerank_target(state);
    Ok((ARERANK.to_owned(), Arc::new(RerankExecutor { target })))
}

fn rerank_target(state: &Arc<ServerState>) -> RerankTarget {
    RerankTarget {
        direct: DirectRerank::from_server(state),
        cache: Arc::clone(&state.shared.chat_calls.1),
        api_base: RuntimeApiBase {
            tables: CatalogTables::new(Arc::clone(&state.shared.model_cost)),
        },
    }
}

// the update_response_metadata step a router executor runs, over the server's cost service and its own token counter
pub(crate) fn router_metadata(
    state: &Arc<ServerState>,
) -> Result<AttemptMetadata, RouterCallsError> {
    let client = Arc::new(state.shared.client.clone());
    let counter = runtime_counter(&state.config, &client, &state.shared.model_cost)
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
            .target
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

    // DirectRerank stamps the answer's metadata before its own object logs it, on a hit as on a miss
    async fn call(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        let args = rerank_args(&request)
            .map_err(|error| CallError::from(plain_error(&error.to_string())))?;
        let response = self.answer(&request, logging, args).await?;
        Ok(CallOutcome::Response(answer_body(&response)?))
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
    // wrapper_async: a hit answers with what set_hidden_params reads from the kwargs and the logging object holding the cache read
    async fn answer(
        &self,
        request: &RequestMap,
        logging: Option<&LoggingHandle>,
        args: AsyncRerankArgs,
    ) -> Result<RerankResponse, CallError> {
        // LiteLLM's router re-raises the SDK's exception object, so its message rides on the class
        let raised = |exception: RerankException| {
            let mut class = exception.class;
            set_class_message(&mut class, exception.message);
            CallError::from(class)
        };
        let mut attempt = self.cache_attempt(request, logging, &args.model).await;
        if let Some((lookup, held)) = attempt.as_mut()
            && let Found::Hit { answer, cache_key } = lookup.found().await
            && let Some(mut response) = hit_response(answer, cache_key)
        {
            stamp_routed_hit(&mut response, &self.api_base, &args.model, request);
            let hit = self
                .direct
                .served_hit(&args.model, request, &mut response, Some(&*held));
            hit.await.map_err(raised)?;
            return Ok(response);
        }
        let response = self.direct.arerank(args).await.map_err(raised)?;
        let stored = attempt.as_ref().map(|(cache, _held)| cache.as_ref());
        store_rerank(stored, &response);
        Ok(response)
    }

    // the client decorator around the litellm.arerank Router._arerank calls keys it on the kwargs the router formed
    async fn cache_attempt(
        &self,
        request: &RequestMap,
        logging: Option<&LoggingHandle>,
        model: &str,
    ) -> Option<(Box<CacheAttempt>, LoggingHandle)> {
        let server = &self.direct.server;
        server.shared.response_cache.get()?;
        let step = self.step().await?;
        let held = match logging {
            Some(handle) => handle.clone(),
            None => hit_logging(server, request, model)?,
        };
        let attempt = step.begin_formed(FormedCall {
            call_type: CachingSupportedCallType::Arerank,
            args: request,
            logging: Some(Arc::clone(&held.state)),
        })?;
        Some((attempt, held))
    }

    // the shared step is built once a cache is on, off the async worker
    async fn step(&self) -> Option<&ResponseCacheStep> {
        let server = &self.direct.server;
        let built = self
            .cache
            .get_or_init(|| async {
                let state = Arc::clone(server);
                let job = server.shared.client.tracker.spawn_blocking(move || {
                    ResponseCacheStep::new(&state)
                        .inspect_err(
                            |error| tracing::warn!(%error, "the response cache step is off"),
                        )
                        .ok()
                });
                job.await
                    .inspect_err(
                        |error| tracing::warn!(%error, "the response cache step was not built"),
                    )
                    .ok()
                    .flatten()
            })
            .await;
        built.as_ref()
    }
}

// the router's rerank attempt carries no logging object, so the lookup records its hit and cache read on one of its own
fn hit_logging(server: &ServerState, request: &RequestMap, model: &str) -> Option<LoggingHandle> {
    let call_id = if let Some(Json::Text(id)) = request.get("litellm_call_id") {
        id.as_str()
    } else {
        ""
    };
    let state = logging_state(&server.executor.redactor, ARERANK, model, call_id, request)
        .inspect_err(
            |error| tracing::warn!(%error, "the rerank cache lookup has no logging object"),
        )
        .ok()?;
    Some(LoggingHandle {
        state: Arc::new(Mutex::new(state)),
        correlation: Arc::default(),
        deferred: Arc::default(),
    })
}

// LiteLLM raises PermissionDeniedError with an empty provider for a fully blocked model.
fn blocked_model(model: Option<&str>) -> ErrorClass {
    let message = MessagesCallError::Blocked.to_string();
    let details = ResponseDetails::for_provider(message, model.map(str::to_owned), "");
    ErrorClass::PermissionDenied(Box::new(details))
}
