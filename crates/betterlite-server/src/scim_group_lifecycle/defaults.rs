use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::member::{Member, MemberBase, MemberRole};
use betterlite_server_base::key_fields::decode::{to_json, to_object};
use betterlite_server_management::microsoft_group_sync::defaults::TeamDefaults;
use betterlite_server_management::scim_records::MANAGED_TEAM_METADATA_KEY;
use betterlite_server_management::team_request_contracts::create::NewTeamRequest;

use super::error::GroupError;

pub(super) fn team_request(
    defaults: TeamDefaults<'_>,
    id: &str,
    alias: &str,
    members: &[String],
) -> Result<NewTeamRequest, GroupError> {
    let mut fields = match defaults {
        TeamDefaults::Dictionary(values) => values.clone(),
        TeamDefaults::Typed(params) => {
            let mut values = to_object(params)?;
            values.retain(|_key, value| !matches!(value, JsonData::Null));
            values
        }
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
