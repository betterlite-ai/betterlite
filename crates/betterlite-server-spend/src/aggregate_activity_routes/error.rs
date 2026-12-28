use std::fmt::Display;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_analytics::canonical_date::{PublicError, PublicFailure, raise_public};
use betterlite_error::envelope::DetailBody;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_server_base::management_guards::error::ManagementGuardError;
use betterlite_server_base::proxy_helpers::checks::ProxyCheckError;
use betterlite_server_management::management_effects::wrapper::ManagementFailure;
use betterlite_server_management::organization_activity::error::OrganizationActivityError;
use betterlite_server_management::team_activity::error::TeamActivityError;
use serde::Serialize;

use crate::daily_activity_common::DailyActivityScopeError;
use crate::daily_activity_entities::EntityScopeError;
use crate::daily_activity_entities::agent::AgentReportError;
use crate::daily_activity_scopes::build::ScopesError;

// which route failed: LiteLLM logs the aggregation and the search under different lines
#[derive(Clone, Copy)]
pub(super) enum RouteKind {
    Aggregated,
    Search,
}

pub(super) enum RouteError {
    Http { status: StatusCode, message: String },
    Agent(AgentReportError),
}

// the 500 a dependency raises before any parameter is checked: the missing database, rendered as LiteLLM's detail
pub(super) fn dependency_failure(error: &ProxyCheckError) -> RouteError {
    RouteError::Http {
        status: error.status_code(),
        message: error.to_string(),
    }
}

// an HTTP error raised by the scope step or by get_daily_activity_aggregated keeps its status and detail and is not logged
pub(super) fn public_failure(error: PublicError) -> RouteError {
    RouteError::Http {
        status: StatusCode::from_u16(error.status_code)
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        message: error.detail.error,
    }
}

// the middleware authenticated the request but its principal carries no resolved key
pub(super) fn missing_caller() -> RouteError {
    RouteError::Http {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: "the caller's API key is not resolved".to_owned(),
    }
}

pub(super) fn internal_failure(kind: RouteKind, source: &dyn Display) -> RouteError {
    match kind {
        RouteKind::Aggregated => tracing::error!("Daily activity aggregation failed: {source}"),
        RouteKind::Search => tracing::error!("Daily activity key search failed: {source}"),
    }
    RouteError::Http {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: format!("Failed to fetch analytics: {source}"),
    }
}

pub(super) fn scope_failure(kind: RouteKind, error: DailyActivityScopeError) -> RouteError {
    match error {
        DailyActivityScopeError::Database(proxy) => dependency_failure(&proxy),
        DailyActivityScopeError::Public(public) => public_failure(public),
        DailyActivityScopeError::Resolver(resolver) => resolver_failure(kind, resolver),
    }
}

fn resolver_failure(kind: RouteKind, error: EntityScopeError) -> RouteError {
    match error {
        EntityScopeError::Scopes(ScopesError::Caller(caller)) => caller_failure(kind, &caller),
        EntityScopeError::Scopes(ScopesError::Team(team)) => team_failure(kind, &team),
        EntityScopeError::Scopes(ScopesError::Scope(scope)) => internal_failure(kind, &scope),
        EntityScopeError::Scopes(ScopesError::Denied(denied))
        | EntityScopeError::Denied(denied) => {
            public_failure(raise_public(PublicFailure::ScopeDenied(denied)))
        }
        EntityScopeError::Organization(organization) => organization_failure(kind, &organization),
        EntityScopeError::Agent(agent) => RouteError::Agent(agent),
        raw @ (EntityScopeError::Tag(_) | EntityScopeError::Customer(_)) => {
            internal_failure(kind, &raw)
        }
    }
}

// the guard errors that carry a status are the HTTPException LiteLLM raises; the rest reach the route raw
fn caller_failure(kind: RouteKind, error: &ManagementGuardError) -> RouteError {
    let Some(status) = error.status_code() else {
        return internal_failure(kind, error);
    };
    RouteError::Http {
        status,
        message: error.to_string(),
    }
}

// the user 404s are _daily_activity_error HTTPExceptions; a failed read is raw
fn team_failure(kind: RouteKind, error: &TeamActivityError) -> RouteError {
    if let TeamActivityError::Internal { .. } = error {
        return internal_failure(kind, error);
    }
    RouteError::Http {
        status: error.status_code(),
        message: error.to_string(),
    }
}

// resolve_organization_daily_activity_scope raises the 403 itself; every other failure is a raw read error
fn organization_failure(kind: RouteKind, error: &OrganizationActivityError) -> RouteError {
    if let OrganizationActivityError::Forbidden { .. } = error {
        return RouteError::Http {
            status: StatusCode::FORBIDDEN,
            message: error.to_string(),
        };
    }
    internal_failure(kind, error)
}

pub(super) fn management_failure(error: RouteError) -> ManagementFailure<RouteError> {
    let (status, message) = match &error {
        RouteError::Http { status, message } => (*status, message.clone()),
        RouteError::Agent(agent) => (agent.status_code(), agent.to_string()),
    };
    ManagementFailure {
        exception: failure_facts("HTTPException", message, Some(status.as_u16())),
        error,
    }
}

pub(super) fn finish<Report>(result: Result<Report, RouteError>) -> Response
where
    Report: Serialize,
{
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => render(&error),
    }
}

pub(super) fn render(error: &RouteError) -> Response {
    match error {
        RouteError::Agent(agent) => agent.response(),
        RouteError::Http { status, message } => (
            *status,
            Json(DetailBody {
                detail: ErrorText {
                    error: message.clone(),
                },
            }),
        )
            .into_response(),
    }
}

#[derive(Serialize)]
struct ErrorText {
    error: String,
}
