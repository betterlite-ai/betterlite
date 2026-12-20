use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;

use super::error::TeamMemberBudgetError;
use super::input::TEAM_MEMBER_BUDGET_ID;

// the server writes the id a null or missing metadata map first becomes {}
pub fn set_metadata_budget_id(
    data: &mut BTreeMap<String, JsonData>,
    budget_id: &str,
) -> Result<(), TeamMemberBudgetError> {
    let value = JsonData::String(budget_id.to_owned());
    let metadata = data
        .entry("metadata".to_owned())
        .or_insert_with(|| JsonData::Object(BTreeMap::new()));
    if matches!(metadata, JsonData::Null) {
        *metadata = JsonData::Object(BTreeMap::new());
    }
    let JsonData::Object(entries) = metadata else {
        return Err(TeamMemberBudgetError::MetadataNotObject);
    };
    entries.insert(TEAM_MEMBER_BUDGET_ID.to_owned(), value);
    Ok(())
}
