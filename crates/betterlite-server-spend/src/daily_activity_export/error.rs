use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_analytics::canonical_date::ScopeDenied;
use betterlite_error::envelope::DetailBody;
use betterlite_server_base::management_guards::error::ManagementGuardError;
use betterlite_server_management::organization_activity::error::OrganizationActivityError;
use betterlite_server_management::team_activity::error::TeamActivityError;
use serde::Serialize;

use crate::daily_activity_common::error::DailyActivityScopeError;
use crate::daily_activity_entities::EntityScopeError;
use crate::daily_activity_entities::agent::AgentReportError;
use crate::daily_activity_scopes::build::ScopesError;

// The route's two answers: the HTTPException the handler passes through and the 500 its except block wraps.
#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    #[error(transparent)]
    Agent(AgentReportError),
    #[error("{1}")]
    Http(u16, String),
    #[error("{0}")]
    Failed(String),
}

// both resolver errors wrap the same denial, so one conversion carries its status and reason
impl From<ScopeDenied> for ExportError {
    fn from(denied: ScopeDenied) -> Self {
        Self::Http(denied.status.status_code(), denied.reason)
    }
}

impl ExportError {
    // _resolved_scope raises its date and scope denials and lets every other failure reach the route
    #[must_use]
    pub fn from_scope(error: DailyActivityScopeError) -> Self {
        match error {
            DailyActivityScopeError::Database(database) => {
                Self::Http(database.status_code().as_u16(), database.to_string())
            }
            DailyActivityScopeError::Public(public) => {
                Self::Http(public.status_code, public.detail.error)
            }
            DailyActivityScopeError::Resolver(resolver) => from_resolver(resolver),
        }
    }

    #[must_use]
    pub fn status_code(&self) -> u16 {
        match self {
            Self::Http(status, _) => *status,
            Self::Agent(agent) => agent.status_code().as_u16(),
            Self::Failed(_) => 500,
        }
    }
}

// Only the exceptions the resolvers raise as HTTPException pass through; the daily activity reads' plain errors are wrapped.
fn from_resolver(error: EntityScopeError) -> ExportError {
    match error {
        EntityScopeError::Denied(denied) => ExportError::from(denied),
        EntityScopeError::Scopes(scopes) => match scopes {
            ScopesError::Denied(denied) => ExportError::from(denied),
            ScopesError::Caller(caller) => from_caller(&caller),
            ScopesError::Team(team) => from_team(&team),
            ScopesError::Scope(scope) => ExportError::Failed(scope.to_string()),
        },
        EntityScopeError::Tag(tag) => ExportError::Failed(tag.to_string()),
        EntityScopeError::Organization(organization) => from_organization(&organization),
        EntityScopeError::Customer(customer) => ExportError::Failed(customer.to_string()),
        EntityScopeError::Agent(agent) => ExportError::Agent(agent),
    }
}

fn from_caller(error: &ManagementGuardError) -> ExportError {
    error.status_code().map_or_else(
        || ExportError::Failed(error.to_string()),
        |status| ExportError::Http(status.as_u16(), error.to_string()),
    )
}

// _daily_activity_error answers the team scope's 404s and 400s; a failed read surfaces through the route's except block.
fn from_team(error: &TeamActivityError) -> ExportError {
    let status = error.status_code().as_u16();
    match error {
        TeamActivityError::UserNotFound { .. }
        | TeamActivityError::TeamMembership { .. }
        | TeamActivityError::BadRequest { .. } => ExportError::Http(status, error.to_string()),
        TeamActivityError::Internal { .. } => ExportError::Failed(error.to_string()),
    }
}

// resolve_organization_daily_activity_scope raises the membership denial; its database failures are plain exceptions.
fn from_organization(error: &OrganizationActivityError) -> ExportError {
    match error {
        OrganizationActivityError::Forbidden { .. } => ExportError::Http(403, error.to_string()),
        OrganizationActivityError::DatabaseNotConnected
        | OrganizationActivityError::Database(_)
        | OrganizationActivityError::Organizations(_)
        | OrganizationActivityError::Activity(_) => ExportError::Failed(error.to_string()),
    }
}

#[derive(Serialize)]
struct DetailText {
    error: String,
}

impl IntoResponse for ExportError {
    fn into_response(self) -> Response {
        let (status, reason) = match self {
            Self::Agent(agent) => return agent.response(),
            Self::Http(status, reason) => (status, reason),
            Self::Failed(message) => {
                tracing::error!("Daily activity export failed: {message}");
                (500, format!("Failed to fetch analytics: {message}"))
            }
        };
        let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (
            code,
            Json(DetailBody {
                detail: DetailText { error: reason },
            }),
        )
            .into_response()
    }
}
