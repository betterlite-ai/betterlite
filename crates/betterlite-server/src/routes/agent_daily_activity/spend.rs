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
use betterlite_server_mcp::agent_daily_activity::request::{AgentActivityQuery, AgentPages};
use betterlite_server_mcp::agent_daily_activity::scope::AgentMetadata;
use betterlite_server_spend::daily_activity::pages::error::PagesError;
use betterlite_server_spend::daily_activity::pages::metadata::{EntityMetadata, MetadataFields};
use betterlite_server_spend::daily_activity::pages::read::{
    DailyActivityPageRequest, PageCallbacks, get_daily_activity,
};
use betterlite_server_spend::daily_activity::recovery::scope::ScopeIds;
use betterlite_server_spend::daily_activity_common::DailyActivityDependencies;
use betterlite_server_spend::daily_activity_entities::agent::{
    AgentReportError, AgentScopes, AgentSelection,
};

use super::ReportAgents;

impl AgentScopes for ReportAgents {
    async fn resolve_agents(
        &self,
        ids: Option<Vec<String>>,
        auth: &UserAPIKeyAuth,
    ) -> Result<AgentSelection, AgentReportError> {
        // The concrete resolver future exceeds 18 KiB. Box it here so other entity
        // reports sharing the same dispatch future don't carry that much state.
        let scope = Box::pin(self.0.resolve_scope(ids, auth))
            .await
            .map_err(report_failure)?;
        Ok(AgentSelection {
            agent_ids: scope.agent_ids,
            agent_metadata: names(scope.agent_metadata),
        })
    }
}

fn report_failure(error: AgentActivityError) -> AgentReportError {
    match error {
        AgentActivityError::Access(access) => AgentReportError::Access(access),
        AgentActivityError::Feature(feature) => AgentReportError::Feature(feature),
        AgentActivityError::Store(store) => AgentReportError::Store(store),
    }
}

fn names(metadata: BTreeMap<String, AgentMetadata>) -> EntityMetadata {
    metadata
        .into_iter()
        .map(|(id, agent)| {
            let fields = MetadataFields::from([(
                "agent_name".to_owned(),
                MetadataValue::Text(agent.agent_name),
            )]);
            (id, fields)
        })
        .collect()
}

pub(super) struct Pages(pub(super) DailyActivityDependencies);

impl AgentPages for Pages {
    async fn page(
        &self,
        table: DailyActivityTable,
        query: AgentActivityQuery,
        metadata: BTreeMap<String, AgentMetadata>,
    ) -> Result<DailySpendPage, Box<Response>> {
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
        get_daily_activity(&self.0.repository, &request)
            .await
            .map_err(page_failure)
            .map_err(Box::new)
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
