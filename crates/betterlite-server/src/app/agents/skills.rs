mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_core::api::stored_skill_reads::StoredSkillReads;
use betterlite_core::api::stored_skill_reads::cache::SkillCacheLimits;
use betterlite_core::api::stored_skill_reads::error::StoredSkillReadError;
use betterlite_server_base::custom_url::CustomUrls;
use betterlite_server_mcp::agent_skills_routes::archives::ZipArchiveBuilder;
use betterlite_server_mcp::agent_skills_routes::{self, AgentSkillsState};

use crate::proxy_logging::adapters::skills::repository::OwnedSkillRepository;
use crate::routes::with_request_timeout;
use crate::routing::routing_value_store::wall_clock;
use crate::state::ServerState;
use crate::state::shared::shared_stores;

fn route_state(state: &ServerState) -> Result<AgentSkillsState, StoredSkillReadError> {
    let sections = &state.config.sections;
    let clock = wall_clock();
    let reader = StoredSkillReads::new(
        OwnedSkillRepository::new(shared_stores(&state.shared)),
        SkillCacheLimits::default(),
        Arc::clone(&clock),
    )?;
    let urls = CustomUrls {
        proxy_base_url: sections.proxy_base_url.proxy_base_url.clone(),
    };
    AgentSkillsState::new(
        sections.public_skills_index.public_skills_index,
        Arc::new(reader),
        Arc::new(ZipArchiveBuilder),
        urls,
        clock,
    )
    .map_err(StoredSkillReadError::Cache)
}

pub fn mount_public(router: Router, state: &Arc<ServerState>) -> Router {
    match route_state(state) {
        Ok(discovery) => router.merge(with_request_timeout(agent_skills_routes::routes(discovery))),
        Err(error) => {
            tracing::error!(%error, "cannot initialize the agent skills caches");
            router
        }
    }
}
