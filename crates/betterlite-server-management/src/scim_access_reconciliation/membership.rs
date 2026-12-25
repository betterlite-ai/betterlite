use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::{AuthError, AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_error_types::ProxyErrorTypes;

use crate::team_member_delete::error::{MemberDeleteError, MemberDeleteRejection};
use crate::team_member_writes::error::MemberWriteError;

pub mod error;
pub mod ports;

mod tests;

use self::error::{RosterWriteError, RosterWriteFailure, ScimRosterSyncError, roster_write_status};
use self::ports::TeamMembershipWrite;

// One team membership write: an add is one call, a remove another, and the label is LiteLLM's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RosterWrite {
    Add { user_id: String, team_id: String },
    Remove { user_id: String, team_id: String },
}

impl RosterWrite {
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Add { user_id, team_id } => format!("add {user_id} to {team_id}"),
            Self::Remove { user_id, team_id } => format!("remove {user_id} from {team_id}"),
        }
    }
}

// _collect_roster_write_failures over _attempt_roster_write: every write runs, in order, and the failures come back as values.
pub struct RosterWrites<'deps> {
    pub writes: &'deps dyn TeamMembershipWrite,
}

impl RosterWrites<'_> {
    #[must_use]
    pub async fn run_roster_writes(&self, writes: &[RosterWrite]) -> Vec<RosterWriteFailure> {
        let mut failures = Vec::new();
        for write in writes {
            if let Err(error) = self.attempt(write).await {
                record_failure(&mut failures, write, &error);
            }
        }
        failures
    }

    // patch_team_membership: adds first, then removes, and a batch that failed raises only when asked.
    pub async fn patch_team_membership(
        &self,
        user_id: &str,
        teams_to_add: &[String],
        teams_to_remove: &[String],
        raise_on_error: bool,
    ) -> Result<(), ScimRosterSyncError> {
        let writes = roster_writes(user_id, teams_to_add, teams_to_remove);
        let failures = self.run_roster_writes(&writes).await;
        if failures.is_empty() || !raise_on_error {
            return Ok(());
        }
        Err(ScimRosterSyncError {
            failures,
            attempted: writes.len(),
        })
    }

    // _add_user_to_team and _remove_user_from_team: an existing member and an absent one are no-ops.
    async fn attempt(&self, write: &RosterWrite) -> Result<(), RosterWriteError> {
        let auth = proxy_admin()?;
        match self.writes.write_member(write, &auth).await {
            Ok(()) => Ok(()),
            Err(error) => skip_message(write, &error).map_or_else(
                || Err(error),
                |message| {
                    tracing::debug!("{message}");
                    Ok(())
                },
            ),
        }
    }
}

fn roster_writes(
    user_id: &str,
    teams_to_add: &[String],
    teams_to_remove: &[String],
) -> Vec<RosterWrite> {
    let capacity = teams_to_add.len().saturating_add(teams_to_remove.len());
    let mut writes = Vec::with_capacity(capacity);
    for team_id in teams_to_add {
        writes.push(RosterWrite::Add {
            user_id: user_id.to_owned(),
            team_id: team_id.clone(),
        });
    }
    for team_id in teams_to_remove {
        writes.push(RosterWrite::Remove {
            user_id: user_id.to_owned(),
            team_id: team_id.clone(),
        });
    }
    writes
}

fn record_failure(
    failures: &mut Vec<RosterWriteFailure>,
    write: &RosterWrite,
    error: &RosterWriteError,
) {
    let label = write.label();
    tracing::error!("SCIM roster write failed ({label}): {error}");
    failures.push(RosterWriteFailure {
        description: format!("{label}: {error}"),
        status_code: roster_write_status(error),
    });
}

// LiteLLM's two idempotent cases: the proxy's already-in-team type on an add, and the delete service's absent-user rejection.
fn skip_message(write: &RosterWrite, error: &RosterWriteError) -> Option<String> {
    match (write, error) {
        (RosterWrite::Add { user_id, team_id }, RosterWriteError::Add(write_error))
            if already_in_team(write_error) =>
        {
            Some(format!(
                "User {user_id} is already in team {team_id}, skipping add"
            ))
        }
        (
            RosterWrite::Remove { user_id, team_id },
            RosterWriteError::Remove(MemberDeleteError::Rejection(
                MemberDeleteRejection::UserNotInTeam,
            )),
        ) => Some(format!(
            "User {user_id} is not in team {team_id}, skipping remove"
        )),
        _ => None,
    }
}

// only the ProxyException type makes an add a no-op; the same text in another error is a real failure.
fn already_in_team(error: &MemberWriteError) -> bool {
    let already = ProxyErrorTypes::TeamMemberAlreadyInTeam.to_string();
    matches!(
        error,
        MemberWriteError::Proxy(exception) if exception.error_type == already
    )
}

// UserAPIKeyAuth(user_role=LitellmUserRoles.PROXY_ADMIN): no user, team or key of its own.
pub(crate) fn proxy_admin() -> Result<UserAPIKeyAuth, AuthError> {
    let mut fields = BTreeMap::new();
    fields.insert(
        String::from("user_role"),
        JsonData::String(UserRole::ProxyAdmin.to_string()),
    );
    UserAPIKeyAuth::construct(AuthInput::Dict(fields))
}
