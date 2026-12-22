use std::error::Error;

use async_trait::async_trait;
use betterlite_anthropic::native_compaction::anthropic::ModelInfoLookup;
use betterlite_anthropic::native_compaction::protocol::{CompactionProtocol, Mapping};
use betterlite_logging::logging_privacy::PrivacyContext;

use crate::compaction_executor::CompactionExecutor;
use crate::compaction_history::compactor::ResponsesPrefix;
use crate::compaction_history::contracts::ModelLimits;
use crate::compaction_state::SharedCompactionState;
use crate::router_compaction::error::RouterCompactionError;
use crate::router_compaction::summary::Summary;
use crate::router_predicates::JsonMap;

#[derive(Clone, Debug)]
pub struct CompactorDeployment {
    pub litellm_params: JsonMap,
    pub limits: ModelLimits,
}

#[async_trait]
pub trait CompactionPort: Send + Sync {
    type Error: Error + Send + Sync + 'static;
    type Lookup: ModelInfoLookup + Send + Sync;

    fn lookup(&self) -> &Self::Lookup;

    fn deployments(&self, model_name: &str, received_model_name: &str) -> Vec<CompactorDeployment>;

    async fn count(&self, payload: &JsonMap) -> Result<i64, Self::Error>;
}

#[async_trait]
pub trait SummaryDispatch: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    async fn dispatch(
        &self,
        protocol: CompactionProtocol,
        payload: &Mapping,
        privacy: PrivacyContext,
    ) -> Result<Mapping, Self::Error>;

    // a ContextWindowExceededError of the summary call, which compact_to_fit absorbs like its own
    fn exceeds_window(&self, error: &Self::Error) -> bool;
}

#[derive(Clone, Copy, Debug)]
pub struct Target {
    pub limits: ModelLimits,
    pub pre_call_checks: bool,
}

pub struct Summarizing<'call, PortError> {
    pub state: &'call SharedCompactionState<Summary<PortError>>,
    pub dispatch: &'call dyn SummaryDispatch<Error = PortError>,
    pub executor: Option<&'call dyn CompactionExecutor>,
    pub prefix: &'call dyn ResponsesPrefix,
}

pub struct CompactionCall<'call, Port: CompactionPort> {
    pub port: &'call Port,
    pub target: Target,
    pub privacy: PrivacyContext,
    pub summarizing: Option<Summarizing<'call, Port::Error>>,
}

impl<Port: CompactionPort> CompactionCall<'_, Port> {
    pub async fn count(
        &self,
        payload: &JsonMap,
    ) -> Result<i64, RouterCompactionError<Port::Error>> {
        self.port
            .count(payload)
            .await
            .map_err(RouterCompactionError::Count)
    }
}
