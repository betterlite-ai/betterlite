use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_server_base::management_guards::error::ManagementGuardError;
use betterlite_server_base::proxy_helpers::checks::ProxyCheckError;
use betterlite_server_management::organization_activity::error::OrganizationActivityError;
use betterlite_server_management::team_activity::error::TeamActivityError;
use serde::Serialize;

use crate::daily_activity_common::error::DailyActivityScopeError;
use crate::daily_activity_entities::EntityScopeError;
use crate::daily_activity_scopes::build::ScopesError;

// The route's two answers: the HTTPException the handler passes through and the 500 its except block wraps.
#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    #[error("{reason}")]
    Http { status: u16, reason: String },
    #[error("{message}")]
    Failed { message: String },
}

impl ExportError {
    #[must_use]
    pub const fn http(status: u16, reason: String) -> Self {
        Self::Http { status, reason }
    }

    #[must_use]
    pub const fn failed(message: String) -> Self {
        Self::Failed { message }
    }

    // get_daily_activity_prisma_client's missing handle is an HTTPException, not the route's generic 500
    #[must_use]
    pub fn from_check(error: ProxyCheckError) -> Self {
        Self::http(error.status_code().as_u16(), error.to_string())
    }

    // _resolved_scope raises its date and scope denials and lets every other failure reach the route
    #[must_use]
    pub fn from_scope(error: DailyActivityScopeError) -> Self {
        match error {
            DailyActivityScopeError::Database(database) => Self::from_check(database),
            DailyActivityScopeError::Public(public) => {
                Self::http(public.status_code, public.detail.error)
            }
            DailyActivityScopeError::Resolver(resolver) => Self::from_resolver(resolver),
        }
    }

    #[must_use]
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::Http { status, .. } => *status,
            Self::Failed { .. } => 500,
        }
    }
}

fn from_resolver(error: EntityScopeError) -> ExportError {
    match error {
        EntityScopeError::Denied(denied) => {
            ExportError::http(denied.status.status_code(), denied.reason)
        }
        EntityScopeError::Scopes(scopes) => from_scopes(scopes),
        EntityScopeError::Tag(tag) => ExportError::failed(tag.to_string()),
        EntityScopeError::Organization(organization) => from_organization(organization),
        EntityScopeError::Customer(customer) => ExportError::failed(customer.to_string()),
        EntityScopeError::NotBuilt { entity } => {
            ExportError::failed(format!("{entity} analytics is not built yet"))
        }
    }
}

// Only the exceptions the resolvers raise as HTTPException pass through; the daily activity reads' plain errors are wrapped.
fn from_scopes(error: ScopesError) -> ExportError {
    match error {
        ScopesError::Denied(denied) => {
            ExportError::http(denied.status.status_code(), denied.reason)
        }
        ScopesError::Caller(caller) => from_caller(caller),
        ScopesError::Team(team) => from_team(team),
        ScopesError::Scope(scope) => ExportError::failed(scope.to_string()),
    }
}

fn from_caller(error: ManagementGuardError) -> ExportError {
    match error.status_code() {
        Some(status) => ExportError::http(status.as_u16(), error.to_string()),
        None => ExportError::failed(error.to_string()),
    }
}

// _daily_activity_error answers the team scope's 404s and 400s; a failed read surfaces through the route's except block.
fn from_team(error: TeamActivityError) -> ExportError {
    let status = error.status_code().as_u16();
    match error {
        TeamActivityError::UserNotFound { .. }
        | TeamActivityError::TeamMembership { .. }
        | TeamActivityError::BadRequest { .. } => ExportError::http(status, error.to_string()),
        TeamActivityError::Internal { .. } => ExportError::failed(error.to_string()),
    }
}

// resolve_organization_daily_activity_scope raises the membership denial; its database failures are plain exceptions.
fn from_organization(error: OrganizationActivityError) -> ExportError {
    match &error {
        OrganizationActivityError::Forbidden { .. } => ExportError::http(403, error.to_string()),
        OrganizationActivityError::DatabaseNotConnected
        | OrganizationActivityError::Database(_)
        | OrganizationActivityError::Organizations(_)
        | OrganizationActivityError::Activity(_) => ExportError::failed(error.to_string()),
    }
}

#[derive(Serialize)]
struct DetailBody {
    detail: DetailText,
}

#[derive(Serialize)]
struct DetailText {
    error: String,
}

impl IntoResponse for ExportError {
    fn into_response(self) -> Response {
        let (status, reason) = match self {
            Self::Http { status, reason } => (status, reason),
            Self::Failed { message } => {
                tracing::error!("Daily activity export failed: {message}");
                (500, format!("Failed to fetch analytics: {message}"))
            }
        };
        let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (
            status,
            Json(DetailBody {
                detail: DetailText { error: reason },
            }),
        )
            .into_response()
    }
}
