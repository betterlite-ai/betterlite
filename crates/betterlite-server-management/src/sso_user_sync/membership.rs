use std::collections::BTreeSet;

use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::member::{Member, MemberBase, MemberRole};
use futures_util::future::join_all;

use crate::member_request_contracts::members::{OneOrMany, TeamMemberAddRequest};
use crate::scim_access_reconciliation::membership::proxy_admin;
use crate::user_fields::membership::{TeamAddCall, TeamMemberAdder};

use super::identity::SsoUserIdentity;

const NON_BLOCKING_ADD_FAILURE: &str = "[Non-Blocking] Error trying to add sso user to db";

// create_team_member_add_task: one team_member_add as the proxy admin, every failure logged at debug and swallowed.
pub async fn create_team_member_add_task(
    adder: &dyn TeamMemberAdder,
    user_id: &str,
    team_id: &str,
) {
    let caller = match proxy_admin() {
        Ok(caller) => caller,
        Err(error) => {
            tracing::debug!("{NON_BLOCKING_ADD_FAILURE}: {error}");
            return;
        }
    };
    let request = member_request(user_id, team_id);
    if let Err(error) = adder
        .add_member(&TeamAddCall {
            request: &request,
            caller: &caller,
        })
        .await
    {
        tracing::debug!("{NON_BLOCKING_ADD_FAILURE}: {error}");
    }
}

// add_missing_team_member: only the SSO teams the user is not in, added concurrently.
pub async fn add_missing_team_member(
    adder: &dyn TeamMemberAdder,
    user_id: &str,
    user_teams: &[String],
    sso_teams: &[String],
) {
    let current: BTreeSet<&str> = user_teams.iter().map(String::as_str).collect();
    let wanted: BTreeSet<&str> = sso_teams.iter().map(String::as_str).collect();
    let missing: Vec<&str> = wanted.difference(&current).copied().collect();
    let tasks = missing
        .iter()
        .map(|team_id| create_team_member_add_task(adder, user_id, team_id));
    join_all(tasks).await;
}

// add_user_to_teams_from_sso_response: only a CustomOpenID carries team_ids, and an absent user adds nothing.
pub async fn add_user_to_sso_teams(
    adder: &dyn TeamMemberAdder,
    identity: SsoUserIdentity<'_>,
    user: Option<&LiteLLMUserTable>,
) {
    let Some(stored) = user else {
        tracing::debug!("User not found in LiteLLM DB, skipping team member addition");
        return;
    };
    add_missing_team_member(adder, &stored.user_id, &stored.teams, identity.team_ids()).await;
}

fn member_request(user_id: &str, team_id: &str) -> TeamMemberAddRequest {
    TeamMemberAddRequest {
        member: OneOrMany::One(Member {
            base: MemberBase {
                user_id: Some(user_id.to_owned()),
                user_email: None,
            },
            role: MemberRole::User,
        }),
        team_id: team_id.to_owned(),
        max_budget_in_team: None,
        budget_duration: None,
        allowed_models: None,
    }
}
