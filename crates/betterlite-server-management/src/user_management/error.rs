use std::error::Error;

use super::fields::FieldError;
use crate::key_delegation::error::DelegationError;
use crate::user_fields::duplicates::DuplicateError;
use crate::user_fields::membership::TeamAddError;
use crate::user_fields::projections::TeamIdsError;
use betterlite_auth::user_roles::UserRole;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::management_guards::error::ManagementGuardError;

#[derive(Debug, thiserror::Error)]
pub enum CreateError<Effect: Error + 'static> {
    #[error("{}", CommonProxyErrors::DbNotConnectedError.as_str())]
    NoDatabase,
    #[error(
        "Only proxy admins can create administrative users. Attempted role: {}; caller role: {}", attempted.map_or_else(|| "None".to_owned(), |role| role.to_string()), caller.map_or_else(|| "None".to_owned(), |role| role.to_string())
    )]
    AdministrativeRole {
        attempted: Option<UserRole>,
        caller: Option<UserRole>,
    },
    #[error(transparent)]
    Duration(#[from] ManagementGuardError),
    #[error(transparent)]
    Duplicate(#[from] DuplicateError),
    #[error(transparent)]
    Delegation(#[from] DelegationError),
    #[error(transparent)]
    Fields(#[from] FieldError),
    #[error(transparent)]
    Team(#[from] TeamAddError),
    #[error(transparent)]
    TeamIds(#[from] TeamIdsError),
    #[error("the generated user has no user_id for enrollment")]
    MissingUserId,
    #[error(transparent)]
    Effect(Effect),
}
