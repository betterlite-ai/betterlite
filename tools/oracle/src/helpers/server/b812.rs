use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::team_info::response::table::TeamInfoTeamTable;
use betterlite_server_management::team_info::source::TeamRow;
use serde::Deserialize;
use serde_json::{Value, json};

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    team: Value,
    groups: Vec<AccessGroupTable>,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let row = TeamRow::from_value(
            serde_json::from_value::<JsonData>(input.team.clone()).or_value_error()?,
        )
        .or_value_error()?;
        let mut info = TeamInfoTeamTable::new(row.team);
        let ids = info.base.access_group_ids.clone().unwrap_or_default();
        let groups: BTreeMap<String, AccessGroupTable> = input
            .groups
            .iter()
            .map(|group| (group.access_group_id.clone(), group.clone()))
            .collect();
        if !ids.is_empty() {
            info.resolve_access_groups(&ids, &groups);
        }
        Ok(json!({
            "access_group_models": info.extra.access_group_models,
            "access_group_mcp_server_ids": info.extra.access_group_mcp_server_ids,
            "access_group_agent_ids": info.extra.access_group_agent_ids,
            "access_group_details": info.extra.access_group_details,
        }))
    }
}
