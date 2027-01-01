mod ports;

use std::mem;
use std::sync::{Arc, PoisonError};

use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_router::request_scheduler::service::RequestScheduler;
use betterlite_router::router_compaction::armings::ArmingsError;
use betterlite_router::routing_timeouts::error::TimeoutError;
use betterlite_router_ports::completion_ports::routing::ToolCallViews;
use betterlite_router_ports::proxy_router::error::ProxyRouterError;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_router_ports::router_caches::RouterCaches;
use betterlite_router_ports::router_source::{CallSource, draw_random};
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::completion_request::error::PricingFailure;
use betterlite_sdk::completion_request::ports::RetainedPricing;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::executors::DuplicateCallType;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_generic::RouterGeneric;
use betterlite_tokenizer::count::error::CountError;
use tokio::runtime::Handle;
use tokio::time::Instant;

use self::ports::Wiring;
use super::endpoints::provider::text_stream::pricing::Registered;
use super::endpoints::{Services, provider};
use super::settings::RouterConfig;
use crate::completion::RagCompletion;
use crate::completion::error::SessionError;
use crate::messages::error::SessionError as MessagesBuildError;
use crate::responses::session::SessionState;

#[derive(Debug, thiserror::Error)]
pub(super) enum BuildError {
    #[error("deployment pricing failed: {0}")]
    Pricing(#[from] PricingFailure),
    #[error("router endpoint initialization failed: {0}")]
    Endpoint(#[source] Box<GenericError>),
    #[error("the router could not be built: {0}")]
    Router(#[source] Box<ProxyRouterError>),
    #[error("the tokenizer counter could not be built: {0}")]
    Counter(#[source] Box<CountError>),
    #[error("the compaction armings could not be read: {0}")]
    Armings(#[source] Box<ArmingsError>),
    #[error("the completion target could not be built: {0}")]
    Target(#[source] Box<SessionError>),
    #[error("the messages bridge could not be built: {0}")]
    Messages(#[source] Box<MessagesBuildError>),
    #[error("the router timeouts are invalid: {0}")]
    Timeout(#[source] Box<TimeoutError>),
    #[error("the call executors could not be registered: {0}")]
    Executors(#[source] Box<DuplicateCallType>),
    #[error("the fallback chains could not be read: {0}")]
    Chains(#[source] Box<serde_json::Error>),
}

pub(super) struct AssemblyInput {
    pub(super) pricing: Arc<RetainedPricing>,
    pub(super) config: RouterConfig,
    pub(super) client: ProxiedClient,
    pub(super) caches: RouterCaches,
    pub(super) tool_calls: Arc<dyn ToolCallViews>,
    pub(super) scheduler: Arc<RequestScheduler>,
    pub(super) clock: Arc<dyn WrapperClock>,
    pub(super) runtime: Handle,
}

pub(super) struct Assembled {
    pub(super) target: Arc<RagCompletion>,
    pub(super) session: Arc<SessionState>,
    pub(super) router: Arc<ProxyRouter>,
    pub(super) completion: Arc<RouterCompletion>,
    pub(super) endpoints: Services,
    pub(super) generic: Arc<RouterGeneric>,
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn assemble(mut input: AssemblyInput) -> Result<Assembled, BuildError> {
    let registered = Arc::new(Registered::default());
    let registry = provider::entries(
        &input.client,
        Arc::clone(&input.clock),
        input.config.environment.clone(),
        input.tool_calls.view(None),
        (mem::take(&mut input.config.costs), Arc::clone(&registered)),
    )
    .map_err(|source| BuildError::Endpoint(Box::new(source)))?;
    let session = Arc::clone(&registry.state);
    let calls = CallSource {
        clock: Box::new(Instant::now),
        random: Box::new(move || draw_random(&session.executor)),
    };
    let shared = Arc::clone(&input.pricing);
    let wiring = Wiring::new(input, calls)?;
    *registered.0.lock().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(&wiring.router);
    register_deployments(&wiring.router, &shared)?;
    let target = Arc::new(
        RagCompletion::router(shared).map_err(|source| BuildError::Target(Box::new(source)))?,
    );
    let calls_target = Arc::clone(&target);
    let completion = ports::completion::build(&wiring, calls_target);
    wiring.state.summary.bind(&completion);
    let (generic, endpoints) = ports::generic::build(&wiring, &completion, registry.entries)?;
    wiring.state.summary.bind_generic(&generic);
    Ok(Assembled {
        target,
        session: registry.state,
        router: Arc::clone(&wiring.router),
        completion,
        generic,
        endpoints,
    })
}
// set_model_list registers each deployment again, overwriting only the rates configured this time.
fn register_deployments(
    router: &ProxyRouter,
    pricing: &RetainedPricing,
) -> Result<(), PricingFailure> {
    let catalog = router.catalog_snapshot();
    let registry = router
        .registry
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    for id in catalog.id_index.keys() {
        if let Some(Json::Object(info)) = registry.model_cost.get(id) {
            let provider = text(info, "litellm_provider").unwrap_or("openai");
            pricing.retain(id, provider, info, None)?;
        }
    }
    Ok(())
}
