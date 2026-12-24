use std::convert::Infallible;

use betterlite_auth::model_budget_values::spend_reads::error::SpendReadError;
use betterlite_db::table_ops::rows::RowError;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::team_access::error::TeamAccessError;

use crate::key_info::spend::KeySpendError;
use crate::user_info::source::UserInfoStoreError;
use crate::user_info::teams::TeamServiceError;

pub const DATABASE_NOT_CONNECTED_V1: &str = "Database not connected. Connect a database to your proxy - https://docs.litellm.ai/docs/simple_proxy#managing-auth---virtual-keys";
pub const DATABASE_NOT_CONNECTED_V2: &str = CommonProxyErrors::DbNotConnectedError.as_str();

// Anything the projections cannot render: the JSON layer or the spend cache, each keeping its cause.
#[derive(Debug, thiserror::Error)]
pub enum UserInfoBuildError {
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("the stored key row is not a JSON object")]
    KeyNotObject,
    #[error("the stored user models are not strings")]
    ModelsNotStrings,
    #[error(transparent)]
    SpendCache(#[from] KeySpendError),
}

// Every variant is the exception LiteLLM's handler caught; the B2400 conversion happens at the route.
#[derive(Debug, thiserror::Error)]
pub enum UserInfoError {
    #[error(
        "key not allowed to access this user's info. user_id={user_id}, key's user_id={caller}"
    )]
    Forbidden { user_id: String, caller: String },
    #[error("User {user_id} not found")]
    UserNotFound { user_id: String },
    #[error("User not found: {user_id}")]
    UserNotFoundV2 { user_id: String },
    #[error(
        "user_id is required. Either pass it as a query parameter or authenticate with a user-bound key."
    )]
    UserIdRequired,
    #[error("{0}")]
    DatabaseNotConnectedV1(&'static str),
    #[error("{0}")]
    DatabaseNotConnectedV2(&'static str),
    #[error(transparent)]
    Store(#[from] UserInfoStoreError),
    #[error(transparent)]
    TeamService(#[from] TeamServiceError),
    #[error(transparent)]
    Usage(SpendReadError<Infallible>),
    #[error(transparent)]
    Row(#[from] RowError),
    #[error(transparent)]
    Build(#[from] UserInfoBuildError),
    #[error(transparent)]
    Caller(#[from] TeamAccessError),
}

impl UserInfoError {
    // The status an HTTPException carries; None marks the ordinary exceptions LiteLLM reports with 500.
    #[must_use]
    pub const fn http_status(&self) -> Option<u16> {
        match self {
            Self::Forbidden { .. } => Some(403),
            Self::UserNotFound { .. } | Self::UserNotFoundV2 { .. } => Some(404),
            Self::UserIdRequired => Some(400),
            Self::DatabaseNotConnectedV2(_) => Some(500),
            Self::DatabaseNotConnectedV1(_)
            | Self::Store(_)
            | Self::TeamService(_)
            | Self::Usage(_)
            | Self::Row(_)
            | Self::Build(_)
            | Self::Caller(_) => None,
        }
    }
}
