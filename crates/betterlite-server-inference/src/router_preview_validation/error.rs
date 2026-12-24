use crate::auto_router_access::error::AutoRouterAccessError;
use axum::http::StatusCode;
use betterlite_auth::auth_key_budgets::{KeyBudgetError, expiry::TempBudgetError};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::json_body::BodyError;
use betterlite_server_management::member_router_writes::error::MemberRouterError;
use betterlite_server_management::model_create::error::CreateFailure;
use betterlite_server_management::model_write_fields::error::{Detail, Rejection};

#[derive(Debug, thiserror::Error)]
pub enum PreviewError {
    #[error("{0} is not settable over HTTP")]
    Plugin(&'static str),
    #[error(transparent)]
    Body(#[from] BodyError),
    #[error("request exceeds 1 MiB")]
    TooLarge,
    #[error("invalid request: {0}")]
    Json(#[from] serde_json::Error),
    #[error(
        "User does not have permission to dry-run an auto router. Your role={}. Call as a \
         PROXY_ADMIN, or as a team admin by specifying a team_id.",
        .0.map_or_else(|| "None".to_owned(), |role| role.to_string())
    )]
    TeamRequired(Option<UserRole>),
    #[error("{}", CommonProxyErrors::DbNotConnectedError.as_str())]
    Database,
    #[error("Team id={0} does not exist in db")]
    UnknownTeam(String),
    #[error("team lookup failed")]
    Read(#[from] Box<TeamQueryError>),
    #[error("Cannot verify auto-router model access")]
    NoAccess,
    #[error("Auto-router availability is unavailable")]
    Unavailable,
    #[error("Saved auto router is unavailable")]
    Missing,
    #[error("Cannot check another user's auto router")]
    Foreign,
    #[error(transparent)]
    Member(#[from] MemberRouterError),
    #[error(transparent)]
    Access(#[from] AutoRouterAccessError),
    #[error(transparent)]
    Temporary(#[from] TempBudgetError),
    #[error(transparent)]
    Budget(#[from] KeyBudgetError),
    #[error("Budget has been exceeded! JEV Test Routing requires available budget.")]
    Throttled,
}

impl PreviewError {
    #[must_use]
    pub fn rejection(&self) -> Rejection {
        let internal = || Rejection {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            detail: Detail::Message("Internal Server Error".to_owned()),
        };
        let message = self.to_string();
        let (status, detail) = match self {
            Self::TeamRequired(_) => (StatusCode::FORBIDDEN, Detail::Error(message)),
            Self::UnknownTeam(_) => (StatusCode::BAD_REQUEST, Detail::Error(message)),
            Self::Database => (StatusCode::INTERNAL_SERVER_ERROR, Detail::Error(message)),
            Self::Foreign => (StatusCode::FORBIDDEN, Detail::Message(message)),
            Self::Missing => (StatusCode::NOT_FOUND, Detail::Message(message)),
            Self::Unavailable | Self::NoAccess => {
                (StatusCode::SERVICE_UNAVAILABLE, Detail::Message(message))
            }
            Self::TooLarge | Self::Json(_) | Self::Plugin(_) | Self::Body(_) => {
                (StatusCode::UNPROCESSABLE_ENTITY, Detail::Message(message))
            }
            Self::Budget(KeyBudgetError::Denied(_)) | Self::Throttled => {
                let failure =
                    CreateFailure::proxy(message, ProxyErrorTypes::BudgetExceeded, 400, None);
                (StatusCode::BAD_REQUEST, Detail::Proxy(failure.exception))
            }
            Self::Member(source) => return source.rejection().unwrap_or_else(internal),
            Self::Access(source) => return source.rejection().unwrap_or_else(internal),
            Self::Budget(
                KeyBudgetError::Spend(_) | KeyBudgetError::Alert(_) | KeyBudgetError::Window(_),
            )
            | Self::Read(_)
            | Self::Temporary(_) => return internal(),
        };
        Rejection { status, detail }
    }
}
