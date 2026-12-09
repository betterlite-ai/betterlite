use std::error::Error;
use std::fmt;

use betterlite_auth::resolved_key::auth::AuthError;

use crate::team_member_delete::error::{FailureStatus, MemberDeleteError};
use crate::team_member_writes::error::MemberWriteError;

// RosterWriteFailure: one roster write that did not land, named the way LiteLLM names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterWriteFailure {
    pub description: String,
    pub status_code: u16,
}

// The two member endpoints' errors, plus the proxy-admin principal the SCIM writes build.
#[derive(Debug, thiserror::Error)]
pub enum RosterWriteError {
    #[error(transparent)]
    Add(#[from] MemberWriteError),
    #[error(transparent)]
    Remove(#[from] MemberDeleteError),
    #[error(transparent)]
    Principal(#[from] AuthError),
}

// _roster_write_status: an HTTPException keeps its status, a ProxyException its decimal code, anything else 500.
#[must_use]
pub fn roster_write_status(error: &RosterWriteError) -> u16 {
    match error {
        RosterWriteError::Add(error) => error.status(),
        RosterWriteError::Remove(error) => remove_status(error),
        RosterWriteError::Principal(_) => 500,
    }
}

// The delete endpoint answers its rejections with their own status and every other failure with a 500.
const fn remove_status(error: &MemberDeleteError) -> u16 {
    match error {
        MemberDeleteError::Rejection(rejection) => match rejection.status() {
            FailureStatus::Internal => 500,
            FailureStatus::BadRequest => 400,
            FailureStatus::Forbidden => 403,
        },
        MemberDeleteError::Caller(_)
        | MemberDeleteError::Access(_)
        | MemberDeleteError::Team(_)
        | MemberDeleteError::Database(_)
        | MemberDeleteError::UserRecord(_)
        | MemberDeleteError::KeyRecord(_)
        | MemberDeleteError::Jwt(_)
        | MemberDeleteError::Archive(_)
        | MemberDeleteError::Audit(_)
        | MemberDeleteError::Membership(_)
        | MemberDeleteError::Encode(_)
        | MemberDeleteError::Invalidation(_)
        | MemberDeleteError::MissingRow
        | MemberDeleteError::Timeout { .. } => 500,
    }
}

// SCIMRosterSyncError: every write was attempted, and these are the ones that did not land.
#[derive(Debug)]
pub struct ScimRosterSyncError {
    pub failures: Vec<RosterWriteFailure>,
    pub attempted: usize,
}

impl ScimRosterSyncError {
    // a unanimous batch keeps the failures' status, and a mixed or empty one reports 500
    #[must_use]
    pub fn status_code(&self) -> u16 {
        let mut statuses = self.failures.iter().map(|failure| failure.status_code);
        let Some(first) = statuses.next() else {
            return 500;
        };
        if statuses.all(|status| status == first) {
            return first;
        }
        500
    }
}

impl fmt::Display for ScimRosterSyncError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let descriptions = self
            .failures
            .iter()
            .map(|failure| failure.description.as_str())
            .collect::<Vec<&str>>()
            .join("; ");
        write!(
            formatter,
            "SCIM roster sync failed on {} of {} team membership writes, leaving the roster partially updated. Retry the push to reconcile it. Failed writes: {}",
            self.failures.len(),
            self.attempted,
            descriptions
        )
    }
}

impl Error for ScimRosterSyncError {}
