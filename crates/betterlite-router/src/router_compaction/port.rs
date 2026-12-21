use std::error::Error;

use async_trait::async_trait;
use betterlite_anthropic::native_compaction::anthropic::ModelInfoLookup;
use betterlite_anthropic::native_compaction::protocol::{CompactionProtocol, Mapping};
use betterlite_logging::logging_privacy::PrivacyContext;

use crate::compaction_executor::CompactionExecutor;
use crate::compaction_history::compactor::ResponsesPrefix;
use crate::compaction_history::contracts::ModelLimits;
use crate::compaction_state::SharedCompactionState;
use crate::router_compaction::summary::Summary;
use crate::router_predicates::JsonMap;

// one deployment of a compactor group: its litellm_params and the window get_router_model_info gives it
#[derive(Clone, Debug)]
pub struct CompactorDeployment {
    pub litellm_params: JsonMap,
    pub limits: ModelLimits,
}

// what compaction reads from the Router: the pre-call counter, the model list and the native compaction flags
#[async_trait]
pub trait CompactionPort: Send + Sync {
    type Error: Error + Send + Sync + 'static;
    type Lookup: ModelInfoLookup + Send + Sync;

    fn lookup(&self) -> &Self::Lookup;

    fn deployments(&self, model_name: &str) -> Vec<CompactorDeployment>;

    // Router._count_pre_call_check_tokens over the caller's own tool-call view
    async fn count(&self, payload: &JsonMap) -> Result<i64, Self::Error>;
}

// compaction.dispatch through the router: the summary call a request makes when no executor is installed
#[async_trait]
pub trait SummaryDispatch: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    async fn dispatch(
        &self,
        protocol: CompactionProtocol,
        payload: &Mapping,
        privacy: PrivacyContext,
    ) -> Result<Mapping, Self::Error>;
}

// the picked deployment: its get_router_model_info window and whether the router runs pre-call checks
#[derive(Clone, Copy, Debug)]
pub struct Target {
    pub limits: ModelLimits,
    pub pre_call_checks: bool,
}

// a call that carries LiteLLM's _context_compaction_state, so it can ask for a summary
pub struct Summarizing<'call, PortError> {
    pub state: &'call SharedCompactionState<Summary<PortError>>,
    pub dispatch: &'call dyn SummaryDispatch<Error = PortError>,
    // the compaction_executor context variable: None is the direct router dispatch
    pub executor: Option<&'call dyn CompactionExecutor>,
    // B10454's CachedPrefix over the caller's view of the tool-call cache
    pub prefix: &'call dyn ResponsesPrefix,
}

pub struct CompactionCall<'call, Port: CompactionPort> {
    pub port: &'call Port,
    pub target: Target,
    pub privacy: PrivacyContext,
    pub summarizing: Option<Summarizing<'call, Port::Error>>,
}
