use std::convert::Infallible;

use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::DbSession;
use betterlite_db::team_repository::decoder::TeamRecord;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use crate::member_identity::identity::{
    member_already_in_team, requested_members, resolve_member_identity,
};
use crate::member_request_contracts::members::TeamMemberAddRequest;
use crate::team_member_add_service::error::MemberAddError;

#[cfg(test)]
mod tests;

const WRITE_ROSTER_SQL: &str = r#"UPDATE "LiteLLM_TeamTable" team SET members_with_roles = $1::TEXT::JSONB, updated_at = CURRENT_TIMESTAMP WHERE team_id = $2 RETURNING row_to_json(team)::TEXT"#;

// _update_team_members_list: resolve the whole batch first, then append against the roster as it grows.
pub fn update_team_members_list(
    request: &TeamMemberAddRequest,
    team: &mut LiteLLMTeamTable,
    updated_users: &[LiteLLMUserTable],
) {
    let resolved: Vec<Member> = requested_members(request)
        .into_iter()
        .map(|member| resolve_member_identity(member, updated_users))
        .collect();
    for member in resolved {
        if !member_already_in_team(&member, &team.fields.base.members_with_roles) {
            team.fields.base.members_with_roles.push(member);
        }
    }
}

// _team_tx_db(tx).update(where team_id, data members_with_roles): one UPDATE, None when the team is gone.
pub async fn write_members_with_roles(
    session: &DbSession<'_>,
    team_id: &str,
    members: &[Member],
) -> Result<Option<TeamRecord>, MemberAddError> {
    let roster = serde_json::to_string(members).map_err(MemberAddError::Payload)?;
    let found = session
        .query_opt(WRITE_ROSTER_SQL, &[&roster, &team_id])
        .await
        .map_err(backend::<Infallible>)?;
    let Some(row) = found else {
        return Ok(None);
    };
    let text: String = row.try_get(0).map_err(backend::<Infallible>)?;
    TeamRecord::parse(text.as_bytes())
        .map_err(TeamQueryError::from)
        .map_err(MemberAddError::from)
}
