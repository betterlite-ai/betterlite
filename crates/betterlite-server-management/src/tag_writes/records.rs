use std::collections::{BTreeMap, BTreeSet};

use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_server_base::key_fields::values::Amount;
use rust_decimal::prelude::ToPrimitive as _;
use serde::{Deserialize, Serialize};
use serde_json::Number;

// TagBase declares these fields first, and the two write requests append the eight budget fields.
pub const TAG_FIELDS: [&str; 12] = [
    "name",
    "description",
    "models",
    "model_info",
    "budget_id",
    "max_budget",
    "soft_budget",
    "max_parallel_requests",
    "tpm_limit",
    "rpm_limit",
    "model_max_budget",
    "budget_duration",
];

// TagNewRequest and TagUpdateRequest share every field, and model_fields_set is `supplied`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TagRequest {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub models: Option<Vec<String>>,
    #[serde(default)]
    pub model_info: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub budget_id: Option<String>,
    #[serde(default)]
    pub max_budget: Option<Amount>,
    #[serde(default)]
    pub soft_budget: Option<Amount>,
    #[serde(default)]
    pub max_parallel_requests: Option<i64>,
    #[serde(default)]
    pub tpm_limit: Option<i64>,
    #[serde(default)]
    pub rpm_limit: Option<i64>,
    #[serde(default)]
    pub model_max_budget: Option<Payload>,
    #[serde(default)]
    pub budget_duration: Option<String>,
    #[serde(skip)]
    pub supplied: BTreeSet<String>,
}

impl TagRequest {
    // model_dump(exclude_none=True): every field the model declares that is not None.
    #[must_use]
    pub fn model_dump(&self) -> BTreeMap<String, JsonData> {
        let mut dump = BTreeMap::new();
        self.dump_tag_fields(&mut dump);
        self.dump_budget_fields(&mut dump);
        dump
    }

    fn dump_tag_fields(&self, dump: &mut BTreeMap<String, JsonData>) {
        dump.insert(String::from("name"), JsonData::String(self.name.clone()));
        if let Some(description) = &self.description {
            dump.insert(
                String::from("description"),
                JsonData::String(description.clone()),
            );
        }
        if let Some(models) = &self.models {
            dump.insert(
                String::from("models"),
                JsonData::Array(models.iter().cloned().map(JsonData::String).collect()),
            );
        }
        if let Some(info) = &self.model_info {
            dump.insert(
                String::from("model_info"),
                JsonData::Object(
                    info.iter()
                        .map(|(id, name)| (id.clone(), JsonData::String(name.clone())))
                        .collect(),
                ),
            );
        }
        if let Some(budget_id) = &self.budget_id {
            dump.insert(
                String::from("budget_id"),
                JsonData::String(budget_id.clone()),
            );
        }
    }

    fn dump_budget_fields(&self, dump: &mut BTreeMap<String, JsonData>) {
        if let Some(amount) = self.max_budget {
            dump.insert(String::from("max_budget"), amount_value(amount));
        }
        if let Some(amount) = self.soft_budget {
            dump.insert(String::from("soft_budget"), amount_value(amount));
        }
        if let Some(limit) = self.max_parallel_requests {
            dump.insert(
                String::from("max_parallel_requests"),
                JsonData::Number(Number::from(limit)),
            );
        }
        if let Some(limit) = self.tpm_limit {
            dump.insert(
                String::from("tpm_limit"),
                JsonData::Number(Number::from(limit)),
            );
        }
        if let Some(limit) = self.rpm_limit {
            dump.insert(
                String::from("rpm_limit"),
                JsonData::Number(Number::from(limit)),
            );
        }
        if let Some(payload) = &self.model_max_budget {
            dump.insert(
                String::from("model_max_budget"),
                JsonData::Object(payload.0.clone()),
            );
        }
        if let Some(duration) = &self.budget_duration {
            dump.insert(
                String::from("budget_duration"),
                JsonData::String(duration.clone()),
            );
        }
    }
}

// The untyped dict TagNewRequest accepts for model_max_budget.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct Payload(pub BTreeMap<String, JsonData>);

// TagConfig: the tag row both write routes answer with, and its model_info read from this request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TagConfig {
    pub name: String,
    pub description: Option<String>,
    pub models: Option<Vec<String>>,
    pub model_info: BTreeMap<String, String>,
    pub created_at: String,
    pub updated_at: String,
    pub created_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TagWriteResponse {
    pub message: String,
    pub tag: TagConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TagDeleteResponse {
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TagDeleteRequest {
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TagInfoRequest {
    pub names: Vec<String>,
}

// The LiteLLM_TagTable columns the three routes read back.
#[derive(Debug, Clone, Deserialize)]
pub struct TagRecord {
    pub tag_name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub models: Option<Vec<String>>,
    #[serde(default)]
    pub budget_id: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    #[serde(default)]
    pub created_by: Option<String>,
}

// pydantic dumps a float; a Decimal too large for one is omitted like any other null.
fn amount_value(amount: Amount) -> JsonData {
    amount.0.to_f64().map_or(JsonData::Null, |value| {
        Number::from_f64(value).map_or(JsonData::Null, JsonData::Number)
    })
}
