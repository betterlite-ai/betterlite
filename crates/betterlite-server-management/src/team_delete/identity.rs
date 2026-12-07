use std::collections::BTreeSet;

use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;

// every roster entry that names a user id, the empty string included, as LiteLLM's frozenset keeps it
#[must_use]
pub fn roster_user_ids(team: &LiteLLMTeamTable) -> BTreeSet<String> {
    team.fields
        .base
        .members_with_roles
        .iter()
        .filter_map(|member| member.base.user_id.clone())
        .collect()
}

// the email-only members, which need one case-insensitive user lookup for the whole roster
#[must_use]
pub fn email_only_member_emails(team: &LiteLLMTeamTable) -> BTreeSet<String> {
    team.fields
        .base
        .members_with_roles
        .iter()
        .filter(|member| member.base.user_id.is_none())
        .filter_map(|member| member.base.user_email.clone())
        .collect()
}

// _deleted_team_member_user_ids: the sorted union of the roster ids and the users the emails resolved to
#[must_use]
pub fn member_user_ids(
    team: &LiteLLMTeamTable,
    email_only_users: &[LiteLLMUserTable],
) -> Vec<String> {
    let mut ids = roster_user_ids(team);
    for user in email_only_users {
        ids.insert(user.user_id.clone());
    }
    ids.into_iter().collect()
}
