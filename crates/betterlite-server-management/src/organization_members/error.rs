use axum::response::Response;
use betterlite_config::loader::ConfigError;
use betterlite_db::postgres_store::errors::DbError;
use thiserror::Error;

use crate::member_row_write::error::MemberRowWriteError;

pub const NO_ACCESS_DETAIL: &str = "You do not have access to this organization";

// one failed read or write against the four tables these handlers touch
#[derive(Debug, Error)]
pub enum MemberStoreError {
    #[error("the database statement failed")]
    Query(#[from] DbError),
    #[error("the user row could not be read")]
    User(#[from] MemberRowWriteError),
    #[error("the stored row is not readable")]
    Row(#[source] serde_json::Error),
    #[error("the membership row already exists")]
    Duplicate,
    #[error("the database returned no membership row")]
    MissingRow,
    #[error("the store is unavailable")]
    Unavailable,
}

// The failures the three handlers answer with, each already shaped for its wire form.
#[derive(Debug, Error)]
pub enum MemberError {
    #[error("No db connected")]
    DatabaseNotConnected,
    #[error("You do not have access to this organization")]
    AccessDenied,
    #[error("the organization access check failed")]
    AccessUnavailable,
    #[error("Organization not found for organization_id={0}")]
    OrganizationNotFound(String),
    #[error("Multiple users with this email found in db. Please use 'user_id' instead.")]
    MultipleEmailUsers,
    #[error(
        "Potential NON-Existent or Duplicate user email in DB: Error finding a unique instance of user_email={email} in LiteLLM_UserTable.: {source}"
    )]
    EmailLookup { email: String, source: String },
    #[error(
        "Unique user not found for user_email={0}. Potential duplicate OR non-existent user_email in LiteLLM_UserTable. Use 'user_id' instead."
    )]
    EmailUserMissing(String),
    #[error(
        "Error finding organization membership for user_id={user_id} in organization={organization_id}: {source}"
    )]
    MembershipLookup {
        user_id: String,
        organization_id: String,
        source: String,
    },
    #[error("Member not found in organization for user_id={0}")]
    MemberMissing(String),
    #[error("Member not found in organization={organization_id} for user_id={user_id}")]
    FinalMemberMissing {
        user_id: String,
        organization_id: String,
    },
    #[error(
        "Only PROXY_ADMIN may modify the organization role of a user who is a global PROXY_ADMIN."
    )]
    GlobalAdminProtected,
    #[error(
        "User does not exist in LiteLLM_UserTable. user_id={user_id:?} and user_email={user_email:?}"
    )]
    UserObjectMissing {
        user_id: Option<String>,
        user_email: Option<String>,
    },
    #[error("User not found for user_id={user_id:?} and user_email={user_email:?}")]
    UserMissing {
        user_id: Option<String>,
        user_email: Option<String>,
    },
    #[error("the internal user defaults could not be read")]
    Defaults(#[from] ConfigError),
    #[error("the organization member write failed")]
    Storage(#[from] MemberStoreError),
    #[error("the budget write failed")]
    Budget(Box<Response>),
}
