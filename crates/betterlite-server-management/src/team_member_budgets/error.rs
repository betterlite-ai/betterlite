use std::error::Error;

use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_logging::private_json::error::PrivateJsonError;
use betterlite_server_base::team_access::error::TeamAccessError;

use crate::list_api::problem::ManagementProblem;

// the failures the member budget helpers, their transaction and the bulk route raise
#[derive(Debug, thiserror::Error)]
pub enum TeamMemberBudgetError {
    #[error(transparent)]
    Problem(#[from] ManagementProblem),
    #[error(transparent)]
    Access(#[from] TeamAccessError),
    #[error(transparent)]
    Team(#[from] TeamQueryError),
    #[error(transparent)]
    Database(#[from] MembershipDatabaseError),
    #[error(transparent)]
    Invalidation(#[from] InvalidationError),
    #[error(transparent)]
    Budget(#[from] BudgetWriteError),
    #[error("the caller identity cannot be read")]
    Caller(#[source] serde_json::Error),
    #[error("the team metadata is not a JSON object")]
    MetadataNotObject,
    #[error("the audit value cannot be serialized")]
    Audit(#[from] PrivateJsonError),
}

// the membership read, insert or heal failed; LiteLLM lets the Prisma error propagate
#[derive(Debug, thiserror::Error)]
pub enum MembershipDatabaseError {
    #[error(transparent)]
    Session(#[from] DbError),
    #[error(transparent)]
    Query(#[from] tokio_postgres::Error),
    #[error("the membership row cannot be decoded")]
    Decode(#[from] serde_json::Error),
}

// B829's 4xx refusals cross as their detail; every other failure crosses as the typed source it raised
#[derive(Debug, thiserror::Error)]
pub enum BudgetWriteError {
    #[error("{detail}")]
    Rejected { detail: String },
    #[error("{0}")]
    Failed(#[source] Box<dyn Error + Send + Sync>),
}
