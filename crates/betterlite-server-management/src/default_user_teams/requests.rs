use betterlite_config::sections::default_user_teams::{DefaultTeam, DefaultTeamRole};
use betterlite_db::team_rows::member::{Member, MemberBase, MemberRole};

use crate::member_request_contracts::members::{OneOrMany, TeamMemberAddRequest};

// the Member and TeamMemberAddRequest _add_user_to_team builds for one default team
pub(crate) fn team_request(
    user_id: &str,
    user_email: Option<&str>,
    team: &DefaultTeam,
) -> TeamMemberAddRequest {
    match team {
        DefaultTeam::Id(team_id) => TeamMemberAddRequest {
            member: OneOrMany::One(member(user_id, user_email, MemberRole::User)),
            team_id: team_id.clone(),
            max_budget_in_team: None,
            budget_duration: None,
            allowed_models: None,
        },
        DefaultTeam::Record(record) => TeamMemberAddRequest {
            member: OneOrMany::One(member(user_id, user_email, role(record.user_role))),
            team_id: record.team_id.clone(),
            max_budget_in_team: record.max_budget_in_team,
            budget_duration: None,
            allowed_models: None,
        },
    }
}

fn member(user_id: &str, user_email: Option<&str>, role: MemberRole) -> Member {
    Member {
        base: MemberBase {
            user_id: Some(user_id.to_owned()),
            user_email: user_email.map(str::to_owned),
        },
        role,
    }
}

const fn role(user_role: DefaultTeamRole) -> MemberRole {
    match user_role {
        DefaultTeamRole::User => MemberRole::User,
        DefaultTeamRole::Admin => MemberRole::Admin,
    }
}
