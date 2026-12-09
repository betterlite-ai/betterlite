use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::member_request_contracts::members::TeamMemberAddRequest;
use betterlite_server_management::team_member_add_service::roster::update_team_members_list;
use serde::Deserialize;

pub(crate) struct Op;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    request: TeamMemberAddRequest,
    team: LiteLLMTeamTable,
    updated_users: Vec<LiteLLMUserTable>,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let mut team = input.team.clone();
        update_team_members_list(&input.request, &mut team, &input.updated_users);
        serde_json::to_value(&team.fields.base.members_with_roles).or_value_error()
    }
}
