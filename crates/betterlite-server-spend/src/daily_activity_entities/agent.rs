use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_analytics::daily_metrics::DailySpendPage;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::daily_activity_contracts::identifiers::DailyActivityTable;
use betterlite_error::envelope::DetailBody;
use betterlite_models::decisions::Json as MetadataValue;
use betterlite_server_mcp::agent_daily_activity::error::AgentActivityError;
use betterlite_server_mcp::agent_daily_activity::ports::{
    AgentGrants, AgentRows, AgentsFeatureGate,
};
use betterlite_server_mcp::agent_daily_activity::request::{AgentActivityQuery, AgentPages};
use betterlite_server_mcp::agent_daily_activity::scope::{
    AgentActivityResolver, AgentActivityScope, AgentMetadata,
};
use indexmap::IndexMap;

use super::metadata::metadata_scope;
use super::resolvers::AGENT_RESOLVER;
use super::{EntityScopeContext, EntityScopeError};
use crate::daily_activity::pages::error::PagesError;
use crate::daily_activity::pages::read::{
    DailyActivityPageRequest, PageCallbacks, get_daily_activity,
};
use crate::daily_activity::recovery::scope::ScopeIds;
use crate::daily_activity::rollups::EntityMetadata;
use crate::daily_activity_common::DailyActivityDependencies;
use crate::daily_activity_scopes::build::ResolvedScope;
use crate::daily_activity_scopes::query::EntityQuery;

// Keep the concrete server grants out of the report signatures.
pub trait AgentScopes: Send + Sync + 'static {
    fn resolve_agents(
        &self,
        ids: Option<Vec<String>>,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<AgentActivityScope, AgentActivityError>> + Send;
}

impl<Grants, Rows, Features> AgentScopes for AgentActivityResolver<Grants, Rows, Features>
where
    Grants: AgentGrants + Send + 'static,
    Rows: AgentRows + Send + 'static,
    Features: AgentsFeatureGate + Send + 'static,
{
    async fn resolve_agents(
        &self,
        ids: Option<Vec<String>>,
        auth: &UserAPIKeyAuth,
    ) -> Result<AgentActivityScope, AgentActivityError> {
        self.resolve_scope(ids, auth).await
    }
}

pub(super) async fn resolve_agent<Agents: AgentScopes>(
    context: &EntityScopeContext<'_, Agents>,
    query: &EntityQuery,
) -> Result<ResolvedScope, EntityScopeError> {
    let scope = context
        .agents
        .resolve_agents(query.entity_ids.clone(), context.auth)
        .await?;
    metadata_scope(
        &AGENT_RESOLVER,
        query,
        scope.agent_ids,
        names(scope.agent_metadata),
    )
}

fn names(metadata: BTreeMap<String, AgentMetadata>) -> EntityMetadata {
    metadata
        .into_iter()
        .map(|(id, agent)| {
            let fields = IndexMap::from([(
                "agent_name".to_owned(),
                MetadataValue::Text(agent.agent_name),
            )]);
            (id, fields)
        })
        .collect()
}

impl AgentPages for DailyActivityDependencies {
    async fn page(
        &self,
        table: DailyActivityTable,
        query: AgentActivityQuery,
        metadata: BTreeMap<String, AgentMetadata>,
    ) -> Result<DailySpendPage, Response> {
        let fields = names(metadata);
        let request = DailyActivityPageRequest {
            table,
            entity_id_field: table.metadata().entity_field,
            entity_id: query.agent_ids.map(ScopeIds::Many),
            exclude_entity_ids: query.exclude_agent_ids.unwrap_or_default(),
            start_date: query.start_date.as_deref(),
            end_date: query.end_date.as_deref(),
            model: query.model.as_deref(),
            api_key: query.api_key_hash.map(ScopeIds::One),
            page: query.page,
            page_size: query.page_size,
            timezone_offset_minutes: None,
            include_current_utc_day: false,
            entity_metadata: Some(&fields),
            callbacks: PageCallbacks::default(),
        };
        get_daily_activity(&self.repository, &request)
            .await
            .map_err(page_failure)
    }
}

fn page_failure(error: PagesError) -> Response {
    let (status, message) = if let PagesError::DateRange(range) = error {
        (StatusCode::BAD_REQUEST, range.reason)
    } else {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to fetch analytics: {error}"),
        )
    };
    let detail = BTreeMap::from([("error", message)]);
    (status, Json(DetailBody { detail })).into_response()
}
