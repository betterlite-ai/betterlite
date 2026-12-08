use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use serde::{Deserialize, Serialize};

use crate::scim_projections::timestamps::isoformat;
use crate::tag_reads::error::TagReadError;

mod budget;

pub use self::budget::BudgetTableRecord;

// The one sentence list_tags writes for a tag that only appears in the daily spend table.
pub const DYNAMIC_TAG_DESCRIPTION: &str = "This is just a spend tag that was passed dynamically in a request. It does not control any LLM models.";

// LiteLLM_TagTable with the linked budget row, as _tag_table.find_many(include=...) returns it.
#[derive(Debug, Clone, Deserialize)]
pub struct StoredTagRow {
    pub tag_name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub models: Option<Vec<String>>,
    #[serde(default)]
    pub model_info: Option<JsonData>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    #[serde(default)]
    pub created_by: Option<String>,
    #[serde(default)]
    pub litellm_budget_table: Option<BudgetTableRecord>,
}

// One group_by(by=["tag"], min=created_at, max=updated_at) row of LiteLLM_DailyTagSpend.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DynamicTagGroup {
    pub tag: String,
    #[serde(default)]
    pub created_at: Option<Timestamp>,
    #[serde(default)]
    pub updated_at: Option<Timestamp>,
}

// TagConfig with the linked budget record, the stored half of /tag/list and the values of /tag/info.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoredTagEntry {
    pub name: String,
    pub description: Option<String>,
    pub models: Option<Vec<String>>,
    pub model_info: JsonData,
    pub created_at: String,
    pub updated_at: String,
    pub created_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub litellm_budget_table: Option<BudgetTableRecord>,
}

// The bare dict list_tags appends for a tag no stored row names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DynamicTagEntry {
    pub name: String,
    pub description: &'static str,
    pub models: Option<Vec<String>>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
}

// list_of_tags + dynamic_tag_config: two shapes in one array, so the variants stay separate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum TagListEntry {
    Stored(StoredTagEntry),
    Dynamic(DynamicTagEntry),
}

pub type TagInfoResponse = BTreeMap<String, StoredTagEntry>;

impl StoredTagRow {
    pub fn into_entry(self) -> Result<StoredTagEntry, TagReadError> {
        let model_info = model_info_value(self.model_info)?;
        Ok(StoredTagEntry {
            name: self.tag_name,
            description: self.description,
            models: self.models,
            model_info,
            created_at: utc_isoformat(self.created_at),
            updated_at: utc_isoformat(self.updated_at),
            created_by: self.created_by,
            litellm_budget_table: self
                .litellm_budget_table
                .map(BudgetTableRecord::with_zulu_dates)
                .transpose()?,
        })
    }
}

// Prisma hands the proxy every stored time as an aware UTC datetime, and isoformat then writes the offset.
#[must_use]
pub fn utc_isoformat(time: Timestamp) -> String {
    isoformat(Timestamp::Aware(time.utc().fixed_offset()))
}

// info_tag parses a stored JSON string and otherwise answers the column as it is; no column is the empty map.
fn model_info_value(stored: Option<JsonData>) -> Result<JsonData, TagReadError> {
    let Some(value) = stored else {
        return Ok(JsonData::Object(BTreeMap::new()));
    };
    match value {
        JsonData::String(text) => serde_json::from_str(&text).map_err(TagReadError::Decode),
        JsonData::Null => Ok(JsonData::Object(BTreeMap::new())),
        other @ (JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::Array(_)
        | JsonData::Object(_)) => Ok(other),
    }
}
