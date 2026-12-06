use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Serialize, Serializer};

// LiteLLM's HTTPException(detail={"error": message}); FastAPI renders it as {"detail": {"error": message}}
pub const DB_NOT_CONNECTED_MEMBERS_ME: &str = "Database not connected. Connect a database to your proxy - https://docs.litellm.ai/docs/simple_proxy#managing-auth---virtual-keys";
// _types.py's CommonProxyErrors.db_not_connected_error, the 400 list_available_teams raises first
pub const DB_NOT_CONNECTED_AVAILABLE: &str = "DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys";
pub const NO_USER_ID: &str =
    "API key has no associated user_id; cannot resolve 'me' for team membership.";
// access.py's team_access_denied: HTTPException(403, detail="You do not have access to this team")
pub const ACCESS_DENIED: &str = "You do not have access to this team";
pub const USER_NOT_FOUND: &str = "User not found";
// proxy_server.py's otel_unhandled_exception_handler body for a plain Exception
const INTERNAL_MESSAGE: &str = "Internal server error";
const INTERNAL_TYPE: &str = "internal_server_error";

#[must_use]
pub fn not_a_member(user_id: &str, team_id: &str) -> String {
    format!("User user_id={user_id} is not a member of team_id={team_id}.")
}

// auth_checks.py get_team_object reports every failure of its database read with this detail
#[must_use]
pub fn team_not_found(team_id: &str) -> String {
    format!("Team doesn't exist in db. Team={team_id}. Create team via `/team/new` call.")
}

// block_team and unblock_team use a plain find_unique and their own 404 detail
#[must_use]
pub fn team_not_found_for_block(team_id: &str) -> String {
    format!("Team not found, passed team_id={team_id}")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum TeamStateBody {
    DetailError { detail: DetailError },
    DetailText { detail: String },
    Internal { error: InternalError },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DetailError {
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InternalError {
    pub message: String,
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{body:?}")]
pub struct TeamStateError {
    pub status: StatusCode,
    pub body: TeamStateBody,
}

impl Serialize for TeamStateError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.body.serialize(serializer)
    }
}

impl IntoResponse for TeamStateError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

impl TeamStateError {
    #[must_use]
    pub fn detail_error(status: StatusCode, message: String) -> Self {
        Self {
            status,
            body: TeamStateBody::DetailError {
                detail: DetailError { error: message },
            },
        }
    }

    #[must_use]
    pub fn detail_text(status: StatusCode, message: String) -> Self {
        Self {
            status,
            body: TeamStateBody::DetailText { detail: message },
        }
    }

    // a plain Exception has no detail; the global handler answers an internal server error
    #[must_use]
    pub fn internal() -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            body: TeamStateBody::Internal {
                error: InternalError {
                    message: INTERNAL_MESSAGE.to_owned(),
                    kind: INTERNAL_TYPE.to_owned(),
                },
            },
        }
    }
}
