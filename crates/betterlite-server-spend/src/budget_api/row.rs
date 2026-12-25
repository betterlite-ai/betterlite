use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::table_ops::rows::RowError;
use betterlite_server_management::key_policy_fields::{microsecond_precision, zulu_datetime};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use serde::{Deserialize, Serialize};
use serde_json::Number;

// A LiteLLM_BudgetTable row as Prisma returns it, dates as JSON text and model_max_budget as the stored mapping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BudgetRow {
    pub budget_id: Option<String>,
    #[serde(with = "rust_decimal::serde::float_option")]
    pub max_budget: Option<Decimal>,
    #[serde(with = "rust_decimal::serde::float_option")]
    pub soft_budget: Option<Decimal>,
    pub max_parallel_requests: Option<i64>,
    pub tpm_limit: Option<i64>,
    pub rpm_limit: Option<i64>,
    pub tpd_limit: Option<i64>,
    pub model_max_budget: Option<JsonData>,
    pub budget_duration: Option<String>,
    pub budget_reset_at: Option<String>,
    pub allowed_models: Option<Vec<String>>,
    #[serde(with = "rust_decimal::serde::float_option")]
    pub temp_budget_increase: Option<Decimal>,
    pub temp_budget_expiry: Option<String>,
    pub created_at: String,
    pub created_by: String,
    pub updated_at: String,
    pub updated_by: String,
    // Prisma declares these eight relation edges on LiteLLM_BudgetTable, and FastAPI serializes an unloaded one as null.
    pub organization: Option<JsonData>,
    pub projects: Option<JsonData>,
    pub keys: Option<JsonData>,
    pub end_users: Option<JsonData>,
    pub tags: Option<JsonData>,
    pub model_access_groups: Option<JsonData>,
    pub team_membership: Option<JsonData>,
    pub organization_membership: Option<JsonData>,
}

#[derive(Deserialize)]
struct StoredRow {
    #[serde(default)]
    budget_id: Option<String>,
    #[serde(default, with = "rust_decimal::serde::arbitrary_precision_option")]
    max_budget: Option<Decimal>,
    #[serde(default, with = "rust_decimal::serde::arbitrary_precision_option")]
    soft_budget: Option<Decimal>,
    #[serde(default)]
    max_parallel_requests: Option<i64>,
    #[serde(default)]
    tpm_limit: Option<i64>,
    #[serde(default)]
    rpm_limit: Option<i64>,
    #[serde(default)]
    tpd_limit: Option<i64>,
    #[serde(default)]
    model_max_budget: Option<JsonData>,
    #[serde(default)]
    budget_duration: Option<String>,
    #[serde(default)]
    budget_reset_at: Option<Timestamp>,
    #[serde(default)]
    allowed_models: Option<Vec<String>>,
    #[serde(default, with = "rust_decimal::serde::arbitrary_precision_option")]
    temp_budget_increase: Option<Decimal>,
    #[serde(default)]
    temp_budget_expiry: Option<Timestamp>,
    created_at: Timestamp,
    created_by: String,
    updated_at: Timestamp,
    updated_by: String,
}

// LiteLLM lists the value Prisma returns for a Float column, a Python float, so 5 comes back as 5.0.
fn amount_number(amount: Decimal) -> JsonData {
    amount
        .to_f64()
        .and_then(Number::from_f64)
        .map_or(JsonData::Null, JsonData::Number)
}

impl StoredRow {
    fn into_row(self) -> BudgetRow {
        BudgetRow {
            budget_id: self.budget_id,
            max_budget: self.max_budget,
            soft_budget: self.soft_budget,
            max_parallel_requests: self.max_parallel_requests,
            tpm_limit: self.tpm_limit,
            rpm_limit: self.rpm_limit,
            tpd_limit: self.tpd_limit,
            model_max_budget: self.model_max_budget,
            budget_duration: self.budget_duration,
            budget_reset_at: self
                .budget_reset_at
                .map(|timestamp| zulu_datetime(microsecond_precision(timestamp.utc()))),
            allowed_models: self.allowed_models,
            temp_budget_increase: self.temp_budget_increase,
            temp_budget_expiry: self
                .temp_budget_expiry
                .map(|timestamp| zulu_datetime(microsecond_precision(timestamp.utc()))),
            created_at: zulu_datetime(microsecond_precision(self.created_at.utc())),
            created_by: self.created_by,
            updated_at: zulu_datetime(microsecond_precision(self.updated_at.utc())),
            updated_by: self.updated_by,
            organization: None,
            projects: None,
            keys: None,
            end_users: None,
            tags: None,
            model_access_groups: None,
            team_membership: None,
            organization_membership: None,
        }
    }
}

impl BudgetRow {
    pub fn decode_row(text: &str) -> Result<Self, RowError> {
        serde_json::from_str::<StoredRow>(text)
            .map_err(RowError::Model)
            .map(StoredRow::into_row)
    }

    // The stored value of one of the eight fields /budget/settings lists, as the row holds it.
    #[must_use]
    pub fn settings_value(&self, field: &str) -> JsonData {
        match field {
            "max_budget" => self.max_budget.map_or(JsonData::Null, amount_number),
            "soft_budget" => self.soft_budget.map_or(JsonData::Null, amount_number),
            "max_parallel_requests" => self.max_parallel_requests.map_or(JsonData::Null, |limit| {
                JsonData::Number(Number::from(limit))
            }),
            "tpm_limit" => self.tpm_limit.map_or(JsonData::Null, |limit| {
                JsonData::Number(Number::from(limit))
            }),
            "rpm_limit" => self.rpm_limit.map_or(JsonData::Null, |limit| {
                JsonData::Number(Number::from(limit))
            }),
            "tpd_limit" => self.tpd_limit.map_or(JsonData::Null, |limit| {
                JsonData::Number(Number::from(limit))
            }),
            "budget_duration" => self
                .budget_duration
                .clone()
                .map_or(JsonData::Null, JsonData::String),
            "model_max_budget" => self.model_max_budget.clone().unwrap_or(JsonData::Null),
            _ => JsonData::Null,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SettingsField {
    pub name: &'static str,
    pub field_type: &'static str,
    pub description: &'static str,
}

// The eight BudgetNewRequest fields /budget/settings lists, in the model's declaration order.
pub const SETTINGS_FIELDS: [SettingsField; 8] = [
    SettingsField {
        name: "max_budget",
        field_type: "Float",
        description: "Requests will fail if this budget (in USD) is exceeded.",
    },
    SettingsField {
        name: "soft_budget",
        field_type: "Float",
        description: "Requests will NOT fail if this is exceeded. Will fire alerting though.",
    },
    SettingsField {
        name: "max_parallel_requests",
        field_type: "Integer",
        description: "Max concurrent requests allowed for this budget id.",
    },
    SettingsField {
        name: "tpm_limit",
        field_type: "Integer",
        description: "Max tokens per minute, allowed for this budget id.",
    },
    SettingsField {
        name: "rpm_limit",
        field_type: "Integer",
        description: "Max requests per minute, allowed for this budget id.",
    },
    SettingsField {
        name: "tpd_limit",
        field_type: "Integer",
        description: "Max tokens per day, charged by batch submissions, allowed for this budget id.",
    },
    SettingsField {
        name: "budget_duration",
        field_type: "String",
        description: "Max duration budget should be set for (e.g. '1hr', '1d', '28d')",
    },
    SettingsField {
        name: "model_max_budget",
        field_type: "Object",
        description: "Max budget for each model (e.g. {'gpt-4o': {'max_budget': '0.0000001', 'budget_duration': '1d', 'tpm_limit': 1000, 'rpm_limit': 1000}})",
    },
];

// A bool on the wire; the newtype keeps struct_excessive_bools off a record that declares three.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ConfigFlag(pub bool);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfigList {
    pub field_name: &'static str,
    pub field_type: &'static str,
    pub field_description: &'static str,
    pub field_value: JsonData,
    pub stored_in_db: ConfigFlag,
    pub field_default_value: JsonData,
    pub premium_field: ConfigFlag,
    pub nested_fields: Option<Vec<JsonData>>,
    pub field_options: Option<Vec<String>>,
    pub field_tab: Option<String>,
    pub source: &'static str,
    pub editable: ConfigFlag,
}

impl ConfigList {
    const fn descriptor(field: SettingsField, value: JsonData) -> Self {
        Self {
            field_name: field.name,
            field_type: field.field_type,
            field_description: field.description,
            field_value: value,
            stored_in_db: ConfigFlag(true),
            field_default_value: JsonData::Null,
            premium_field: ConfigFlag(false),
            nested_fields: None,
            field_options: None,
            field_tab: None,
            source: "unset",
            editable: ConfigFlag(true),
        }
    }
}

#[must_use]
pub fn settings_descriptors(row: Option<&BudgetRow>) -> Vec<ConfigList> {
    SETTINGS_FIELDS
        .into_iter()
        .map(|field| {
            let value = row.map_or(JsonData::Null, |found| found.settings_value(field.name));
            ConfigList::descriptor(field, value)
        })
        .collect()
}
