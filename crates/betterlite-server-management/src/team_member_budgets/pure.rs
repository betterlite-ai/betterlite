use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::member::Member;

use super::input::{MemberBudgetLimits, TEAM_MEMBER_BUDGET_ID, TEAM_MEMBER_FIELDS};

// ast-grep-ignore: no-long-names
pub fn strip_system_managed_metadata_keys(metadata: &mut JsonData) {
    if let JsonData::Object(entries) = metadata {
        entries.remove(TEAM_MEMBER_BUDGET_ID);
    }
}

// _clean_team_member_fields: the four input-only request fields never reach the team row
pub fn clean_team_member_fields(data: &mut BTreeMap<String, JsonData>) {
    for field in TEAM_MEMBER_FIELDS {
        data.remove(field);
    }
}

// should_create_budget: zero and empty still count, because only None is unset
#[must_use]
pub const fn should_create_budget(limits: &MemberBudgetLimits) -> bool {
    limits.team_member_budget.is_some()
        || limits.team_member_rpm_limit.is_some()
        || limits.team_member_tpm_limit.is_some()
        || limits.team_member_budget_duration.is_some()
}

// team-<alias with spaces replaced by hyphens>-budget-<uuid hex>, or team-budget-<uuid hex>
#[must_use]
pub fn generated_budget_id(team_alias: Option<&str>, hex: &str) -> String {
    team_alias.map_or_else(
        || format!("team-budget-{hex}"),
        |alias| format!("team-{}-budget-{hex}", alias.replace(' ', "-")),
    )
}

// The member duration wins when sent, even as null; otherwise the member's non-null duration, then the team's non-empty duration
#[must_use]
pub fn create_duration(
    team_duration: Option<&str>,
    member_duration: Option<&str>,
    member_duration_supplied: bool,
) -> Option<String> {
    if member_duration_supplied {
        return member_duration.map(str::to_owned);
    }
    if let Some(duration) = member_duration {
        return Some(duration.to_owned());
    }
    team_duration
        .filter(|duration| !duration.is_empty())
        .map(str::to_owned)
}

// _roster_user_id: an explicit id must be on the roster and never falls back to the email
#[must_use]
pub fn roster_user_id(
    user_id: Option<&str>,
    user_email: Option<&str>,
    roster: &[Member],
) -> Option<String> {
    if let Some(requested) = user_id {
        let present = roster
            .iter()
            .any(|member| member.base.user_id.as_deref() == Some(requested));
        return present.then(|| requested.to_owned());
    }
    let email = user_email?;
    roster
        .iter()
        .find(|member| member.base.user_email.as_deref() == Some(email))
        .and_then(|member| member.base.user_id.clone())
}
