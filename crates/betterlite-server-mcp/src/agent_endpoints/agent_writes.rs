pub mod card;
pub mod create;
pub mod error;
pub mod identity_request;
pub mod pg;
pub mod registry;
pub mod remove;
mod response;
mod state;
mod tests;
pub mod update;

use std::future::Future;

use axum::Router;
use axum::routing::{post, put};
use betterlite_config::types::Config;
use betterlite_core::agents::{AgentConfig, AgentResponse, PatchAgentRequest};
use betterlite_server_base::custom_url::CustomUrls;

use crate::agent_endpoints::agent_reads::AgentReads;
use crate::agent_endpoints::agent_reads::features::AgentFeatureGate;
use crate::agent_persistence::error::AgentPersistenceError;

use self::registry::AgentWriteRegistry;
pub use self::state::AgentWriteState;

const AGENTS_PATH: &str = "/v1/agents";
const AGENT_PATH: &str = "/v1/agents/{agent_id}";

// LiteLLM's four write routes: POST, PUT and PATCH carry the [beta] A2A Agents tag, DELETE the Agents tag.
pub fn agent_write_routes<Store, Reads, Urls, Registry, Features>(
    state: AgentWriteState<Store, Reads, Urls, Registry, Features>,
) -> Router
where
    Store: AgentWriteStore + 'static,
    Reads: AgentReads + 'static,
    Urls: ProxyUrls + 'static,
    Registry: AgentWriteRegistry + 'static,
    Features: AgentFeatureGate + 'static,
{
    Router::new()
        .route(
            AGENTS_PATH,
            post(create::create_agent::<Store, Reads, Urls, Registry, Features>),
        )
        .route(
            AGENT_PATH,
            put(update::update_agent::<AgentConfig, Store, Reads, Urls, Registry, Features>)
                .patch(
                    update::update_agent::<
                        PatchAgentRequest,
                        Store,
                        Reads,
                        Urls,
                        Registry,
                        Features,
                    >,
                )
                .delete(remove::delete_agent::<Store, Reads, Urls, Registry, Features>),
        )
        .with_state(state)
}

// B4777's AgentStore behind the four writes the routes run.
pub trait AgentWriteStore: Send + Sync {
    fn add_agent(
        &self,
        agent: &AgentConfig,
        created_by: &str,
        agent_id: Option<&str>,
    ) -> impl Future<Output = Result<AgentResponse, AgentPersistenceError>> + Send;

    fn update_agent(
        &self,
        agent_id: &str,
        agent: &AgentConfig,
        updated_by: &str,
    ) -> impl Future<Output = Result<AgentResponse, AgentPersistenceError>> + Send;

    fn patch_agent(
        &self,
        agent_id: &str,
        agent: &PatchAgentRequest,
        updated_by: &str,
    ) -> impl Future<Output = Result<AgentResponse, AgentPersistenceError>> + Send;

    fn delete_agent(
        &self,
        agent_id: &str,
    ) -> impl Future<Output = Result<(), AgentPersistenceError>> + Send;
}

// LiteLLM's get_custom_url(request_base_url, route=None), the PROXY_BASE_URL section behind it.
pub trait ProxyUrls: Send + Sync {
    fn custom_url(&self, request_base_url: &str, request_root_path: &str) -> String;
}

impl ProxyUrls for CustomUrls {
    fn custom_url(&self, request_base_url: &str, request_root_path: &str) -> String {
        CustomUrls::custom_url(self, request_base_url, request_root_path)
    }
}

// The PROXY_BASE_URL value as the section holds it: None unset, Some("") when set but empty, never trimmed.
#[must_use]
pub fn proxy_urls(config: &Config) -> CustomUrls {
    CustomUrls {
        proxy_base_url: config.sections.proxy_base_url.proxy_base_url.clone(),
    }
}
