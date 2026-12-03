use super::{AccessReadError, AccessReads, BudgetState, SourceTeam};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::source_identity;
use tracing::{info, warn};
mod tests;

pub(super) async fn checked<R>(
    reads: &R,
    team_id: &str,
    auth: &UserAPIKeyAuth,
    user_id: &str,
) -> Result<Option<SourceTeam>, AccessReadError>
where
    R: AccessReads,
{
    let identity = source_identity(auth);
    let Some(team) = reads.team(team_id, identity.requires_fresh_policy).await? else {
        return Ok(None);
    };
    if !team.member_user_ids.iter().any(|member| member == user_id) {
        return Ok(None);
    }
    let org = team.organization_id.as_deref().or(identity.org_id);
    match reads.team_budget_state(team_id, org, auth).await? {
        BudgetState::Ok => Ok(Some(team)),
        BudgetState::Exceeded => {
            info!("MCP admitted-subject source team {team_id:?} over budget, not a grantor");
            Ok(None)
        }
        BudgetState::Failed(message) => {
            warn!(
                "MCP budget check failed for source team {team_id:?}, skipping source: {message}"
            );
            Ok(None)
        }
    }
}
