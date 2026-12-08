use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;

use super::error::TeamMemberBudgetError;
use super::input::TEAM_MEMBER_BUDGET_ID;

// the server writes the id a null or missing metadata map first becomes {}
pub fn set_metadata_budget_id(
    data: &mut BTreeMap<String, JsonData>,
    budget_id: &str,
) -> Result<(), TeamMemberBudgetError> {
    let metadata = data
        .entry("metadata".to_owned())
        .or_insert_with(|| JsonData::Object(BTreeMap::new()));
    match metadata {
        JsonData::Null => {
            *metadata = JsonData::Object(BTreeMap::from([(
                TEAM_MEMBER_BUDGET_ID.to_owned(),
                JsonData::String(budget_id.to_owned()),
            )]));
        }
        JsonData::Object(entries) => {
            entries.insert(
                TEAM_MEMBER_BUDGET_ID.to_owned(),
                JsonData::String(budget_id.to_owned()),
            );
        }
        JsonData::Bool(_) | JsonData::Number(_) | JsonData::String(_) | JsonData::Array(_) => {
            return Err(TeamMemberBudgetError::MetadataNotObject);
        }
    }
    Ok(())
}
