use std::collections::BTreeMap;
use std::convert::Infallible;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::postgres_store::diagnostics::DriverError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_error::envelope::DetailBody;
use betterlite_server_base::management_rbac::FeatureAccessError;

use super::metadata::metadata_scope;
use super::resolvers::AGENT_RESOLVER;
use super::{EntityScopeContext, EntityScopeError};
use crate::daily_activity::rollups::EntityMetadata;
use crate::daily_activity_scopes::build::ResolvedScope;
use crate::daily_activity_scopes::query::EntityQuery;

pub struct AgentSelection {
    pub agent_ids: Option<Vec<String>>,
    pub agent_metadata: EntityMetadata,
}

#[derive(Debug, thiserror::Error)]
pub enum AgentReportError {
    #[error(transparent)]
    Feature(FeatureAccessError<Infallible>),
    #[error(transparent)]
    Access(AgentAccessError),
    #[error("Failed to fetch analytics: {0}")]
    Store(#[source] DbError<DriverError>),
}

impl AgentReportError {
    #[must_use]
    pub fn status_code(&self) -> StatusCode {
        match self {
            Self::Feature(feature) => feature.status_code(),
            Self::Access(access) => {
                StatusCode::from_u16(access.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
            }
            Self::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    // Only the access policy raises an HTTPException with a string detail.
    pub(crate) fn response(&self) -> Response {
        let status = self.status_code();
        if let Self::Access(access) = self {
            let detail = access.to_string();
            return (status, Json(DetailBody { detail })).into_response();
        }
        let detail = BTreeMap::from([("error", self.to_string())]);
        (status, Json(DetailBody { detail })).into_response()
    }
}

pub trait AgentScopes: Send + Sync + 'static {
    fn resolve_agents(
        &self,
        ids: Option<Vec<String>>,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<AgentSelection, AgentReportError>> + Send;
}

pub(super) async fn resolve_agent<Agents>(
    context: &EntityScopeContext<'_, Agents>,
    query: &EntityQuery,
) -> Result<ResolvedScope, EntityScopeError>
where
    Agents: AgentScopes,
{
    let scope = context
        .agents
        .resolve_agents(query.entity_ids.clone(), context.auth)
        .await?;
    metadata_scope(
        &AGENT_RESOLVER,
        query,
        scope.agent_ids,
        scope.agent_metadata,
    )
}
