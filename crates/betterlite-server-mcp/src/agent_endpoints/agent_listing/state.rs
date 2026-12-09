use std::sync::Arc;

use betterlite_redact::structured::SensitiveDataMasker;

use crate::agent_endpoints::agent_reads::access::{AgentAccessPolicy, AgentRegistryAccess};
use crate::agent_endpoints::agent_reads::features::AgentFeatureGate;
use crate::agent_endpoints::agent_reads::{AgentListSettings, AgentReads};
use crate::agent_endpoints::health::AgentHealthTransport;
use crate::agent_endpoints::search::AgentEmbedders;
use crate::agent_endpoints::search::index::AgentSearchIndex;

// The services B8647 builds for the routes, before the state adds the shared search index and masker.
pub struct AgentReadServices {
    pub settings: Arc<dyn AgentListSettings>,
    pub reads: Arc<dyn AgentReads>,
    pub registry: Arc<dyn AgentRegistryAccess>,
    pub access: Arc<dyn AgentAccessPolicy>,
    pub features: Arc<dyn AgentFeatureGate>,
    pub health: Arc<dyn AgentHealthTransport>,
    pub embedders: Arc<dyn AgentEmbedders>,
}

// Everything both routes read, built once when the server mounts the agents API.
#[derive(Clone)]
pub struct AgentReadState {
    pub settings: Arc<dyn AgentListSettings>,
    pub reads: Arc<dyn AgentReads>,
    pub registry: Arc<dyn AgentRegistryAccess>,
    pub access: Arc<dyn AgentAccessPolicy>,
    pub features: Arc<dyn AgentFeatureGate>,
    pub health: Arc<dyn AgentHealthTransport>,
    pub embedders: Arc<dyn AgentEmbedders>,
    pub index: Arc<AgentSearchIndex>,
    pub masker: Arc<SensitiveDataMasker>,
}

impl AgentReadState {
    #[must_use]
    pub fn new(services: AgentReadServices) -> Self {
        Self {
            settings: services.settings,
            reads: services.reads,
            registry: services.registry,
            access: services.access,
            features: services.features,
            health: services.health,
            embedders: services.embedders,
            // LiteLLM builds the masker and the search index once, in module globals
            index: Arc::new(AgentSearchIndex::default()),
            masker: Arc::new(SensitiveDataMasker::default()),
        }
    }
}
