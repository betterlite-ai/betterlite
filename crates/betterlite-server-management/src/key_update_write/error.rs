use crate::access_group_sync::key::KeySyncError;
use crate::key_delegation::error::DelegationError;
use crate::key_limit_policy::error::KeyLimitError;
use crate::key_management::error::{CaughtFailure, DetailValue};
use crate::key_patch_fields::error::KeyPatchError;
use crate::key_policy_fields::columns::ColumnError;
use crate::key_policy_fields::hooks::HookPolicyError;
use crate::key_reassignment::error::KeyReassignmentError;
use betterlite_auth::auth_limit_inputs::error::AuthLimitInputsError;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_db::key_user_writes::KeyUserWriteError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_server_base::management_guards::error::ManagementGuardError;
use betterlite_server_base::team_access::error::TeamAccessError;

#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error(transparent)]
    Database(#[from] DbError),
    #[error(transparent)]
    Write(#[from] KeyUserWriteError),
    #[error(transparent)]
    Sync(#[from] KeySyncError),
    #[error("invalid prepared field {field}")]
    Field {
        field: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("not a key column: {0}")]
    UnknownColumn(String),
    #[error(transparent)]
    Patch(#[from] KeyPatchError),
    #[error(transparent)]
    Delegation(#[from] DelegationError),
    #[error(transparent)]
    Guard(#[from] ManagementGuardError),
    #[error(transparent)]
    Batch(#[from] AuthLimitInputsError),
    #[error(transparent)]
    Existing(Box<KeyReassignmentError>),
    #[error(transparent)]
    Team(Box<TeamLookupError>),
    #[error(transparent)]
    TeamAccess(#[from] TeamAccessError),
    #[error(transparent)]
    Hook(#[from] HookPolicyError),
    #[error(transparent)]
    Limit(#[from] KeyLimitError),
    #[error(transparent)]
    Column(#[from] ColumnError),
    #[error("{0:?}")]
    Validation(CaughtFailure),
    #[error("HTTP {status}: {detail:?}")]
    Http { status: u16, detail: DetailValue },
    #[error("{0}")]
    Value(&'static str),
}

impl From<KeyReassignmentError> for UpdateError {
    fn from(source: KeyReassignmentError) -> Self {
        Self::Existing(Box::new(source))
    }
}
impl From<TeamLookupError> for UpdateError {
    fn from(source: TeamLookupError) -> Self {
        Self::Team(Box::new(source))
    }
}
