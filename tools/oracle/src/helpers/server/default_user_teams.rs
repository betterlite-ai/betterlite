use std::collections::BTreeMap;

use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sections::default_user_teams::{
    DefaultTeam, DefaultTeamRole, Settings, teams,
};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::default_user_teams::enrollment::check_if_default_team_set;
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{Value, json};

// the same default_internal_user_params mapping the config section reads, with no environment lookup to run
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    defaults: Option<BTreeMap<String, JsonData>>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let user_params = input.defaults.as_ref().map(default_params);
        let configured = teams(user_params.as_ref()).or_config_error()?;
        let settings = Settings { teams: configured };
        Ok(answer(check_if_default_team_set(&settings)))
    }
}

fn default_params(source: &BTreeMap<String, JsonData>) -> DefaultUserParams {
    let mut values: IndexMap<String, JsonData> = IndexMap::new();
    for (key, value) in source {
        values.insert(key.clone(), value.clone());
    }
    DefaultUserParams { values }
}

// check_if_default_team_set on the wire: no teams, or each team as its id or a record with a normalized budget
fn answer(teams: Option<&[DefaultTeam]>) -> Value {
    let Some(teams) = teams else {
        return Value::Null;
    };
    Value::Array(teams.iter().map(entry).collect())
}

fn entry(team: &DefaultTeam) -> Value {
    match team {
        DefaultTeam::Id(team_id) => Value::String(team_id.clone()),
        DefaultTeam::Record(record) => json!({
            "team_id": record.team_id,
            "max_budget_in_team": record
                .max_budget_in_team
                .map(|budget| budget.normalize().to_string()),
            "user_role": match record.user_role {
                DefaultTeamRole::User => "user",
                DefaultTeamRole::Admin => "admin",
            },
        }),
    }
}
