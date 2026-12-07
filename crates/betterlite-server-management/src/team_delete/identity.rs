use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use std::collections::BTreeSet;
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
#[must_use]
pub fn member_user_ids(
    team: &LiteLLMTeamTable,
    email_only_users: &[LiteLLMUserTable],
) -> Vec<String> {
    let mut ids: BTreeSet<String> = team
        .fields
        .base
        .members_with_roles
        .iter()
        .filter_map(|member| member.base.user_id.clone())
        .collect();
    for user in email_only_users {
        ids.insert(user.user_id.clone());
    }
    ids.into_iter().collect()
}
