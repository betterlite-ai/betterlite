mod ports;

use std::sync::Arc;

use betterlite_http::proxy::ProxiedClient;
use betterlite_redact::error::RedactionError;
use betterlite_router::request_scheduler::service::RequestScheduler;
use betterlite_router::router_compaction::armings::ArmingsError;
use betterlite_router::routing_timeouts::error::TimeoutError;
use betterlite_router_ports::proxy_router::error::ProxyRouterError;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_router_ports::router_caches::RouterCaches;
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_call_contract::executors::DuplicateCallType;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_generic::RouterGeneric;
use betterlite_tokenizer::count::error::CountError;
use tokio::runtime::Handle;

use self::ports::Wiring;
use super::messages::{MessagesBuildError, RouterMessages};
use super::settings::RouterConfig;
use crate::completion::RagCompletion;
use crate::completion::error::SessionError;

#[derive(Debug, thiserror::Error)]
pub(super) enum BuildError {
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
    #[error("the tool call cache could not be built: {0}")]
    Redaction(#[source] Box<RedactionError>),
    #[error("the call executors could not be registered: {0}")]
    Executors(#[source] Box<DuplicateCallType>),
    #[error("the fallback chains could not be read: {0}")]
    Chains(#[source] Box<serde_json::Error>),
}

pub(super) struct AssemblyInput {
    pub(super) config: RouterConfig,
    pub(super) client: ProxiedClient,
    pub(super) caches: RouterCaches,
    pub(super) scheduler: Arc<RequestScheduler>,
    pub(super) clock: Arc<dyn WrapperClock>,
    pub(super) runtime: Handle,
}

pub(super) struct Assembled {
    pub(super) router: Arc<ProxyRouter>,
    pub(super) completion: Arc<RouterCompletion>,
    pub(super) generic: Arc<RouterGeneric>,
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn assemble(input: AssemblyInput) -> Result<Assembled, BuildError> {
    let wiring = Wiring::new(input)?;
    let target = target()?;
    let completion = ports::completion::build(&wiring, target)?;
    wiring.state.summary.bind(&completion);
    let messages = RouterMessages::build(wiring.client.clone(), wiring.environment.clone())
        .map_err(|source| BuildError::Messages(Box::new(source)))?;
    let generic = ports::generic::build(&wiring, &completion, Arc::new(messages))?;
    wiring.state.summary.bind_generic(&generic);
    Ok(Assembled {
        router: Arc::clone(&wiring.router),
        completion,
        generic,
    })
}

#[cfg_attr(test, mutants::skip)]
fn target() -> Result<Arc<dyn CallTarget>, BuildError> {
    let completion =
        RagCompletion::build("{}", "{}").map_err(|source| BuildError::Target(Box::new(source)))?;
    Ok(Arc::new(completion))
}
