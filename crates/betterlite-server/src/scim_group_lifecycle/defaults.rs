use std::collections::BTreeMap;

use betterlite_config::microsoft_group_sync::load_graph_settings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::member::{Member, MemberBase, MemberRole};
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_server_base::key_fields::decode::{to_json, to_object};
use betterlite_server_management::microsoft_group_sync::defaults::TeamDefaults;
use betterlite_server_management::scim_records::MANAGED_TEAM_METADATA_KEY;
use betterlite_server_management::team_request_contracts::create::NewTeamRequest;

use super::error::GroupError;
use crate::state::ServerState;

pub(super) fn request(
    server: &ServerState,
    id: &str,
    alias: &str,
    members: &[String],
) -> Result<NewTeamRequest, GroupError> {
    // The team limit view drops extra keys such as metadata and loses explicit nulls.
    let Some(ConfigValue::Object(section)) = server.config.document.values.get("litellm_settings")
    else {
        return team_request(None, id, alias, members);
    };
    let params = section.get("default_team_params").map(document);
    let source = serde_json::to_string(&BTreeMap::from([(
        "litellm_settings",
        BTreeMap::from([("default_team_params", params)]),
    )]))?;
    let loaded = load_graph_settings(&source, &server.shared.environment)?;
    let defaults = loaded
        .default_team_params
        .as_ref()
        .map(TeamDefaults::Dictionary);
    team_request(defaults, id, alias, members)
}

fn document(value: &ConfigValue) -> JsonData {
    match value {
        ConfigValue::Null => JsonData::Null,
        ConfigValue::Bool(flag) => JsonData::Bool(*flag),
        ConfigValue::Number(number) => JsonData::Number(number.clone()),
        ConfigValue::Text(text) => JsonData::String(text.clone()),
        ConfigValue::List(items) => JsonData::Array(items.iter().map(document).collect()),
        ConfigValue::Object(entries) => JsonData::Object(
            entries
                .iter()
                .map(|(key, item)| (key.clone(), document(item)))
                .collect(),
        ),
    }
}

pub(super) fn team_request(
    defaults: Option<TeamDefaults<'_>>,
    id: &str,
    alias: &str,
    members: &[String],
) -> Result<NewTeamRequest, GroupError> {
    let mut fields = match defaults {
        Some(TeamDefaults::Dictionary(values)) => values.clone(),
        Some(TeamDefaults::Typed(params)) => {
            let mut values = to_object(params)?;
            values.retain(|_key, value| !matches!(value, JsonData::Null));
            values
        }
        None => BTreeMap::new(),
    };
    let mut metadata = if let Some(JsonData::Object(previous)) = fields.remove("metadata") {
        previous
    } else {
        BTreeMap::new()
    };
    metadata.insert(MANAGED_TEAM_METADATA_KEY.to_owned(), JsonData::Bool(true));
    let roster: Vec<_> = members
        .iter()
        .map(|user_id| Member {
            base: MemberBase {
                user_id: Some(user_id.clone()),
                user_email: None,
            },
            role: MemberRole::User,
        })
        .collect();
    fields.insert("metadata".to_owned(), JsonData::Object(metadata));
    fields.insert("team_id".to_owned(), JsonData::String(id.to_owned()));
    fields.insert("team_alias".to_owned(), JsonData::String(alias.to_owned()));
    fields.insert("members_with_roles".to_owned(), to_json(&roster)?);
    Ok(NewTeamRequest::from_value(&JsonData::Object(fields))?)
}
