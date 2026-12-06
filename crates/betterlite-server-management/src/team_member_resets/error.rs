use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_server_base::team_access::error::TeamAccessError;

pub const NO_DATABASE: &str = "DB not connected. prisma_client is None";
pub const ACCESS_DENIED: &str = "You do not have access to this team";
pub const SELF_RESET: &str = "Cannot reset your own spend. Ask a proxy admin.";
pub const NOT_A_FLOAT: &str = "reset_to must be a float";
pub const NOT_FINITE: &str = "reset_to must be a finite number >= 0";
pub const SPEND_RESET_UNAVAILABLE: &str = "Spend was reset in the database, but Redis is unreachable and still holds the pre-reset counter. Retry once Redis is reachable.";

// The errors the two resets raise: LiteLLM's HTTPException details, the lookup's own exception, and the plain dependency failures B003 renders as a 500.
#[derive(Debug, thiserror::Error)]
pub enum ResetError {
    #[error("{NO_DATABASE}")]
    NoDatabase,
    #[error("{ACCESS_DENIED}")]
    AccessDenied,
    #[error("{SELF_RESET}")]
    SelfReset,
    #[error("User {user_id} is not a member of team {team_id}.")]
    NotAMember { user_id: String, team_id: String },
    #[error("{message}")]
    BadRequest { message: String },
    #[error("{SPEND_RESET_UNAVAILABLE}")]
    SpendResetUnavailable(#[source] InvalidationError),
    // FastAPI request validation runs before the handler, so B8411's contract failure is a 422
    #[error("{message}")]
    RequestValidation { message: String },
    #[error(transparent)]
    TeamLookup(#[from] TeamLookupError),
    #[error(transparent)]
    Access(#[from] TeamAccessError),
    #[error(transparent)]
    Database(#[from] ResetDatabaseError),
    #[error(transparent)]
    Invalidation(#[from] InvalidationError),
}

impl ResetError {
    // the status of an HTTPException LiteLLM raises here; None is a dependency exception whose rendering belongs to B003, and the team lookup re-raises its own exception before this
    #[must_use]
    pub const fn status(&self) -> Option<u16> {
        match self {
            Self::NoDatabase => Some(500_u16),
            Self::AccessDenied | Self::SelfReset => Some(403_u16),
            Self::NotAMember { .. } => Some(404_u16),
            Self::BadRequest { .. } => Some(400_u16),
            Self::SpendResetUnavailable(_) => Some(503_u16),
            Self::RequestValidation { .. } => Some(422_u16),
            Self::TeamLookup(_) | Self::Access(_) | Self::Database(_) | Self::Invalidation(_) => {
                None
            }
        }
    }
}

// the membership read, write or budget check failed; LiteLLM lets the Prisma error propagate
#[derive(Debug, thiserror::Error)]
pub enum ResetDatabaseError {
    #[error(transparent)]
    Session(#[from] DbError),
    #[error(transparent)]
    Query(#[from] tokio_postgres::Error),
    #[error(transparent)]
    Decode(#[from] serde_json::Error),
}
