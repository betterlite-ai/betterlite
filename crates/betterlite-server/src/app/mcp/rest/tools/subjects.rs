mod tests;
use super::{Ports, search::RequestSearch};
use crate::proxy_logging::adapters::skills::repository::OwnedSkillRepository;
use crate::routes::agent_daily_activity::resolver;
use crate::server::chat_setup::vertex_embedding::media_clock;
use crate::state::shared::routed_stores;
use async_trait::async_trait;
use betterlite_auth::agent_access::listing::accessible_agents;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::agents::AgentResponse;
use betterlite_core::skills::search::{
    SkillSearchOutcome as Skills, SkillSearchRuntime, search_skills, skill_search_result,
};
use betterlite_core::skills::store::HostedSkillStore;
use betterlite_db::managed_resource_rows::skills::SkillTable;
use betterlite_semantic::Embedder;
use betterlite_server_base::{
    auth_context::AuthContext,
    management_rbac::{FeatureAccessError, FeatureName, guard::check_feature_access},
};
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_mcp::agent_endpoints::search::{
    AgentEmbedders, AgentSearchOutcome as Agents, AgentSearchRuntime, agent_search_result,
    search_agents,
};
use betterlite_server_mcp::mcp::search_handlers::ports::{
    SearchPortError as Error, SearchPorts, SearchSettings as _,
};
use betterlite_server_mcp::mcp::search_handlers::types::{
    AccessibleAgent as Agent, AccessibleSkill as Skill, AgentSearchOutcome, AgentSearchRequest,
    CallerScope, SearchOutcome as Outcome, SkillSearchOutcome, SkillSearchRequest,
};
use std::{convert::Infallible, fmt::Display, sync::Arc};
use tokio::sync::OnceCell;

pub(super) struct Subjects<'request> {
    pub ports: &'request Ports,
    pub auth: AuthContext,
    pub key: &'request UserAPIKeyAuth,
    pub settings: RequestSearch<'request>,
    pub agents: OnceCell<Vec<AgentResponse>>,
    pub skills: OnceCell<Vec<SkillTable>>,
}
fn failure<E>(error: E) -> Error
where
    E: Display,
{
    Error {
        gateway: None,
        detail: error.to_string(),
    }
}
fn grants<T>(allowed: &OnceCell<Vec<T>>, top_k: i64) -> Result<(&[T], usize), Error> {
    let rows = allowed
        .get()
        .ok_or_else(|| failure("missing search grants"))?;
    let limit = usize::try_from(top_k).map_err(failure)?;
    Ok((rows, limit))
}
impl AgentEmbedders for Subjects<'_> {
    fn embedder_for(&self, embedding_model: &str, _: &AuthContext) -> Option<Box<dyn Embedder>> {
        Some(self.settings.llm_router()?.embedder(embedding_model))
    }
}
#[async_trait]
impl SearchPorts for Subjects<'_> {
    async fn check_feature_access_for_user(
        &self,
        caller: &CallerScope,
        feature: FeatureName,
    ) -> Result<(), FeatureAccessError<Infallible>> {
        let state = &self.ports.state;
        let agents = &state.jwt_team_authorization.agents;
        let service = resolver(state, agents.callers.users.as_ref());
        let gate = &service.features;
        check_feature_access(
            caller.role,
            caller.user_id.as_deref(),
            feature,
            &gate.settings,
            &gate.privileges,
        )
        .await
    }
    async fn accessible_agents(&self, _caller: &CallerScope) -> Result<Vec<Agent>, Error> {
        let access = &self.ports.state.jwt_team_authorization.agents.access;
        let agents = self
            .agents
            .get_or_try_init(|| async {
                let loaded = Box::pin(accessible_agents(access, self.key, None)).await;
                convert(&loaded.map_err(failure)?).map_err(failure)
            })
            .await?;
        Ok(agents
            .iter()
            .map(|row| Agent {
                agent_id: row.agent_id.clone(),
                agent_name: row.agent_name.clone(),
            })
            .collect())
    }
    async fn search_agents(
        &self,
        AgentSearchRequest { query, top_k }: AgentSearchRequest<'_>,
        _agents: &[Agent],
        embedding_model: Option<&str>,
        _caller: &CallerScope,
    ) -> Result<AgentSearchOutcome, Error> {
        let (agents, limit) = grants(&self.agents, top_k)?;
        let runtime = AgentSearchRuntime {
            caller: &self.auth,
            embedders: self,
            index: &self.ports.agent_index,
        };
        match search_agents(query, agents, limit, embedding_model, runtime).await {
            Ok(Agents::Hits(hits)) => Ok(Outcome::Hits(
                hits.iter().map(agent_search_result).collect(),
            )),
            Ok(Agents::NotConfigured { reason }) => Ok(Outcome::NotConfigured { reason }),
            Ok(Agents::EmbeddingFailed { reason }) => Ok(Outcome::EmbeddingFailed { reason }),
            Err(error) => Err(failure(error)),
        }
    }
    async fn accessible_skills(&self, _caller: &CallerScope) -> Result<Vec<Skill>, Error> {
        let state = &self.ports.state;
        let next = state.executor.next_id;
        let rows = OwnedSkillRepository::new(routed_stores(state));
        let id = Arc::new(move || next().to_string());
        let store = HostedSkillStore::new(rows, id, media_clock()).map_err(failure)?;
        let skills = self
            .skills
            .get_or_try_init(|| store.list_skills_for_search(Some(&self.auth.principal)))
            .await
            .map_err(failure)?;
        Ok(skills
            .iter()
            .map(|row| Skill {
                skill_id: row.skill_id.clone(),
                description: row.description.clone(),
                display_title: row.display_title.clone(),
            })
            .collect())
    }
    async fn search_skills(
        &self,
        request: SkillSearchRequest<'_>,
        _skills: &[Skill],
        embedding_model: Option<&str>,
        _caller: &CallerScope,
    ) -> Result<SkillSearchOutcome, Error> {
        let embedder = embedding_model.and_then(|model| self.embedder_for(model, &self.auth));
        let runtime = SkillSearchRuntime {
            embedder: embedder.as_deref(),
            embedding_model,
            index: &self.ports.skill_index,
        };
        let (rows, count) = grants(&self.skills, request.top_k)?;
        search_skills(request.query, rows, count, runtime)
            .await
            .map(skill_outcome)
            .map_err(failure)
    }
}
fn skill_outcome(result: Skills) -> SkillSearchOutcome {
    match result {
        Skills::Hits(hits) => Outcome::Hits(hits.iter().map(skill_search_result).collect()),
        Skills::NotConfigured { reason } | Skills::UnsupportedProvider { reason } => {
            Outcome::NotConfigured { reason }
        }
        Skills::EmbeddingFailed { reason } => Outcome::EmbeddingFailed { reason },
    }
}
