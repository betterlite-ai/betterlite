use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_db::daily_activity_repository::DailyActivityRepositoryError;
use betterlite_server_base::management_guards::error::ManagementGuardError;
use betterlite_server_base::proxy_helpers::checks::ProxyCheckError;
use betterlite_server_management::organization_activity::error::OrganizationActivityError;
use betterlite_server_management::team_activity::error::TeamActivityError;
use serde::Serialize;

use crate::daily_activity_common::DailyActivityScopeError;
use crate::daily_activity_entities::EntityScopeError;
use crate::daily_activity_scopes::build::ScopesError;

// The route raises an HTTPException the way LiteLLM's handlers do: an already-HTTP failure passes through its status, and any other failure becomes the 500 "Failed to fetch analytics" detail
#[derive(Debug, thiserror::Error)]
pub(crate) enum RouteError {
    #[error("{error}")]
    Http { status: u16, error: String },
    #[error("Failed to fetch analytics: {message}")]
    Analytics { message: String },
}

// The resolver callable that LiteLLM stores on its resolver becomes a match on B3094's Entity enum, so a route takes the entity and dispatches through B3095
impl From<DailyActivityScopeError> for RouteError {
    fn from(error: DailyActivityScopeError) -> Self {
        match error {
            DailyActivityScopeError::Public(public) => Self::Http {
                status: public.status_code,
                error: public.detail.error,
            },
            DailyActivityScopeError::Database(check) => Self::from(check),
            DailyActivityScopeError::Resolver(resolver) => Self::from(resolver),
        }
    }
}

impl From<ProxyCheckError> for RouteError {
    fn from(error: ProxyCheckError) -> Self {
        let status = error.status_code().as_u16();
        let message = error.to_string();
        Self::Http {
            status,
            error: message,
        }
    }
}

impl From<EntityScopeError> for RouteError {
    fn from(error: EntityScopeError) -> Self {
        match error {
            EntityScopeError::Denied(denied) => Self::Http {
                status: denied.status.status_code(),
                error: denied.reason,
            },
            EntityScopeError::Scopes(scopes) => Self::from(scopes),
            EntityScopeError::Tag(tag) => Self::Analytics {
                message: tag.to_string(),
            },
            EntityScopeError::Organization(organization) => Self::from(organization),
            EntityScopeError::Customer(customer) => Self::Analytics {
                message: customer.to_string(),
            },
            EntityScopeError::NotBuilt { entity } => Self::Analytics {
                message: format!("{entity} analytics is not built yet"),
            },
        }
    }
}

// _resolve_organization raises its 403 as an HTTPException; its reads fail as plain exceptions the route turns into the analytics 500
impl From<OrganizationActivityError> for RouteError {
    fn from(error: OrganizationActivityError) -> Self {
        match &error {
            OrganizationActivityError::Forbidden { .. } => Self::Http {
                status: 403,
                error: error.to_string(),
            },
            OrganizationActivityError::DatabaseNotConnected
            | OrganizationActivityError::Database(_)
            | OrganizationActivityError::Organizations(_)
            | OrganizationActivityError::Activity(_) => Self::Analytics {
                message: error.to_string(),
            },
        }
    }
}

// _daily_activity_error raises the team scope's 4xx errors as HTTPExceptions; a failed read inside the scope is a plain exception
impl From<TeamActivityError> for RouteError {
    fn from(error: TeamActivityError) -> Self {
        match &error {
            TeamActivityError::UserNotFound { .. }
            | TeamActivityError::TeamMembership { .. }
            | TeamActivityError::BadRequest { .. } => Self::Http {
                status: error.status_code().as_u16(),
                error: error.to_string(),
            },
            TeamActivityError::Internal { .. } => Self::Analytics {
                message: error.to_string(),
            },
        }
    }
}

// the guards raise HTTPExceptions except MetadataNotAnObject, which betterlite reports as a plain failure
impl From<ManagementGuardError> for RouteError {
    fn from(error: ManagementGuardError) -> Self {
        let Some(status) = error.status_code() else {
            return Self::Analytics {
                message: error.to_string(),
            };
        };
        Self::Http {
            status: status.as_u16(),
            error: error.to_string(),
        }
    }
}

impl From<ScopesError> for RouteError {
    fn from(error: ScopesError) -> Self {
        match error {
            ScopesError::Denied(denied) => Self::Http {
                status: denied.status.status_code(),
                error: denied.reason,
            },
            ScopesError::Caller(caller) => Self::from(caller),
            ScopesError::Team(team) => Self::from(team),
            ScopesError::Scope(scope) => Self::Analytics {
                message: scope.to_string(),
            },
        }
    }
}

impl From<DailyActivityRepositoryError> for RouteError {
    fn from(error: DailyActivityRepositoryError) -> Self {
        Self::Analytics {
            message: error.to_string(),
        }
    }
}

impl From<RouteCallerError> for RouteError {
    fn from(error: RouteCallerError) -> Self {
        Self::Analytics {
            message: error.to_string(),
        }
    }
}

impl RouteError {
    pub(super) const fn status_code(&self) -> u16 {
        match self {
            Self::Http { status, .. } => *status,
            Self::Analytics { .. } => 500,
        }
    }

    // the repository and resolver failures log the route's own line, and only the HTTP errors stay quiet
    pub(super) fn into_response(self, line: FailureLine) -> Response {
        match self {
            Self::Http { status, error } => http_response(status, error),
            Self::Analytics { message } => {
                line.log(&message);
                let error = format!("Failed to fetch analytics: {message}");
                http_response(500, error)
            }
        }
    }
}

// The failure the route logs before it answers, one line per route as the Python logger.exception calls do
#[derive(Clone, Copy)]
pub(super) enum FailureLine {
    KeyPage,
    ModelTopKeys,
    CacheLeakage,
}

impl FailureLine {
    fn log(self, message: &str) {
        match self {
            Self::KeyPage => tracing::error!("Daily activity key page failed: {message}"),
            Self::ModelTopKeys => {
                tracing::error!("Daily activity model top keys failed: {message}")
            }
            Self::CacheLeakage => {
                tracing::error!("Daily activity cache leakage keys failed: {message}");
            }
        }
    }
}

// The dependency failures FastAPI answers before the handler runs, and the route's own internal failures, share the {"detail": {"error": ...}} envelope
pub(super) fn http_response(status: u16, error: String) -> Response {
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = RouteErrorBody {
        detail: RouteErrorText { error },
    };
    (code, Json(body)).into_response()
}

// The caller projection builds the UserAPIKeyAuth from a JWT principal with no key record, so the two conversions it can fail on stay separate
#[derive(Debug, thiserror::Error)]
pub(crate) enum RouteCallerError {
    #[error(transparent)]
    Identity(#[from] serde_json::Error),
    #[error(transparent)]
    Construct(#[from] AuthError),
}

#[derive(Serialize)]
pub(super) struct RouteErrorBody {
    pub(super) detail: RouteErrorText,
}

#[derive(Serialize)]
pub(super) struct RouteErrorText {
    pub(super) error: String,
}
