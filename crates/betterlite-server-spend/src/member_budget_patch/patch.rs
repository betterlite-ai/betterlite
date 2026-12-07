use std::collections::{BTreeMap, BTreeSet};

use betterlite_core::budget_reset::compute_budget_reset_at;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_management::key_policy_fields::{microsecond_precision, zulu_datetime};
use rust_decimal::prelude::ToPrimitive as _;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Number;

use crate::budget_api::values::BudgetResetClock;
use crate::member_budget_patch::error::MemberBudgetError;

// The request fields a member patch maps onto budget columns, in LiteLLM's mapping order.
pub const MEMBER_BUDGET_PATCH_FIELDS: [(&str, &str); 7] = [
    ("max_budget_in_team", "max_budget"),
    ("tpm_limit", "tpm_limit"),
    ("rpm_limit", "rpm_limit"),
    ("budget_duration", "budget_duration"),
    ("allowed_models", "allowed_models"),
    ("temp_budget_increase", "temp_budget_increase"),
    ("temp_budget_expiry", "temp_budget_expiry"),
];

// _TEAM_MEMBER_BUDGET_LIMIT_FIELDS: the budget columns that can make a row meaningful.
pub const TEAM_MEMBER_BUDGET_LIMIT_FIELDS: [&str; 10] = [
    "max_budget",
    "soft_budget",
    "max_parallel_requests",
    "tpm_limit",
    "rpm_limit",
    "model_max_budget",
    "budget_duration",
    "allowed_models",
    "temp_budget_increase",
    "temp_budget_expiry",
];

// _TEMP_BUDGET_FIELDS: the pair a temporary-only patch may touch without copying permanent limits.
pub const TEMP_BUDGET_FIELDS: [&str; 2] = ["temp_budget_increase", "temp_budget_expiry"];

pub const BUDGET_RESET_AT: &str = "budget_reset_at";

pub type BudgetPatch = BTreeMap<String, JsonData>;

// The request-model fields a member patch reads; a field outside `supplied` was never sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MemberBudgetField {
    MaxBudgetInTeam,
    TpmLimit,
    RpmLimit,
    BudgetDuration,
    AllowedModels,
    TempBudgetIncrease,
    TempBudgetExpiry,
}

impl MemberBudgetField {
    pub const ALL: [Self; 7] = [
        Self::MaxBudgetInTeam,
        Self::TpmLimit,
        Self::RpmLimit,
        Self::BudgetDuration,
        Self::AllowedModels,
        Self::TempBudgetIncrease,
        Self::TempBudgetExpiry,
    ];

    #[must_use]
    pub const fn request_name(self) -> &'static str {
        match self {
            Self::MaxBudgetInTeam => "max_budget_in_team",
            Self::TpmLimit => "tpm_limit",
            Self::RpmLimit => "rpm_limit",
            Self::BudgetDuration => "budget_duration",
            Self::AllowedModels => "allowed_models",
            Self::TempBudgetIncrease => "temp_budget_increase",
            Self::TempBudgetExpiry => "temp_budget_expiry",
        }
    }

    #[must_use]
    pub const fn column(self) -> &'static str {
        match self {
            Self::MaxBudgetInTeam => "max_budget",
            Self::TpmLimit => "tpm_limit",
            Self::RpmLimit => "rpm_limit",
            Self::BudgetDuration => "budget_duration",
            Self::AllowedModels => "allowed_models",
            Self::TempBudgetIncrease => "temp_budget_increase",
            Self::TempBudgetExpiry => "temp_budget_expiry",
        }
    }

    #[must_use]
    pub fn from_request_name(name: &str) -> Option<Self> {
        MEMBER_BUDGET_PATCH_FIELDS
            .iter()
            .position(|(request, _)| *request == name)
            .and_then(|index| Self::ALL.get(index).copied())
    }
}

// The member-update request surface member_budget_patch reads, with pydantic's model_fields_set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemberBudgetPatchSource {
    pub max_budget_in_team: Option<Amount>,
    pub tpm_limit: Option<i64>,
    pub rpm_limit: Option<i64>,
    pub budget_duration: Option<String>,
    pub allowed_models: Option<Vec<String>>,
    pub temp_budget_increase: Option<Amount>,
    pub temp_budget_expiry: Option<Timestamp>,
    pub supplied: BTreeSet<MemberBudgetField>,
}

impl MemberBudgetPatchSource {
    // model_validate keeps explicit nulls in model_fields_set and drops fields the body never carried.
    pub fn from_provided(provided: &BTreeMap<String, JsonData>) -> Result<Self, MemberBudgetError> {
        let mut source = Self::default();
        for (name, value) in provided {
            let Some(field) = MemberBudgetField::from_request_name(name) else {
                continue;
            };
            source.supplied.insert(field);
            if matches!(value, JsonData::Null) {
                continue;
            }
            match field {
                MemberBudgetField::MaxBudgetInTeam => {
                    source.max_budget_in_team = Some(decode_field(value, name)?);
                }
                MemberBudgetField::TpmLimit => source.tpm_limit = Some(decode_field(value, name)?),
                MemberBudgetField::RpmLimit => source.rpm_limit = Some(decode_field(value, name)?),
                MemberBudgetField::BudgetDuration => {
                    source.budget_duration = Some(decode_field(value, name)?);
                }
                MemberBudgetField::AllowedModels => {
                    source.allowed_models = Some(decode_field(value, name)?);
                }
                MemberBudgetField::TempBudgetIncrease => {
                    source.temp_budget_increase = Some(decode_field(value, name)?);
                }
                MemberBudgetField::TempBudgetExpiry => {
                    source.temp_budget_expiry = Some(decode_field(value, name)?);
                }
            }
        }
        Ok(source)
    }

    fn column_value(&self, field: MemberBudgetField) -> JsonData {
        match field {
            MemberBudgetField::MaxBudgetInTeam => {
                self.max_budget_in_team.map_or(JsonData::Null, money_value)
            }
            MemberBudgetField::TpmLimit => self.tpm_limit.map_or(JsonData::Null, integer_value),
            MemberBudgetField::RpmLimit => self.rpm_limit.map_or(JsonData::Null, integer_value),
            MemberBudgetField::BudgetDuration => self
                .budget_duration
                .as_ref()
                .map_or(JsonData::Null, |duration| {
                    JsonData::String(duration.clone())
                }),
            MemberBudgetField::AllowedModels => self
                .allowed_models
                .as_ref()
                .map_or(JsonData::Null, |models| list_value(models)),
            MemberBudgetField::TempBudgetIncrease => self
                .temp_budget_increase
                .map_or(JsonData::Null, money_value),
            MemberBudgetField::TempBudgetExpiry => self
                .temp_budget_expiry
                .map_or(JsonData::Null, timestamp_value),
        }
    }
}

fn decode_field<T>(value: &JsonData, field: &'static str) -> Result<T, MemberBudgetError>
where
    T: DeserializeOwned,
{
    serde_json::from_value(value.clone())
        .map_err(|source| MemberBudgetError::Field { field, source })
}

#[must_use]
pub fn money_value(amount: Amount) -> JsonData {
    amount
        .0
        .to_f64()
        .and_then(Number::from_f64)
        .map_or(JsonData::Null, JsonData::Number)
}

#[must_use]
pub fn integer_value(limit: i64) -> JsonData {
    JsonData::Number(Number::from(limit))
}

#[must_use]
pub fn list_value(models: &[String]) -> JsonData {
    JsonData::Array(models.iter().cloned().map(JsonData::String).collect())
}

#[must_use]
pub fn timestamp_value(timestamp: Timestamp) -> JsonData {
    JsonData::String(zulu_datetime(microsecond_precision(timestamp.utc())))
}

// get_budget_reset_time: the reset window a sent duration starts at the caller's clock.
pub fn reset_value(
    duration: &str,
    clock: &BudgetResetClock<'_>,
) -> Result<JsonData, MemberBudgetError> {
    let reset = compute_budget_reset_at(duration, clock.settings, clock.now, clock.database)
        .map_err(MemberBudgetError::Reset)?;
    Ok(JsonData::String(zulu_datetime(microsecond_precision(
        reset.instant,
    ))))
}

// member_budget_patch: only the fields the request set, each mapped to its budget column.
#[must_use]
pub fn member_budget_patch(source: &MemberBudgetPatchSource) -> BudgetPatch {
    let mut patch = BudgetPatch::new();
    for field in MemberBudgetField::ALL {
        if source.supplied.contains(&field) {
            patch.insert(field.column().to_owned(), source.column_value(field));
        }
    }
    patch
}

// A value as pydantic's model_dump keeps it: a caller-supplied tuple stays a tuple.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PrismaValue {
    Scalar { value: JsonData },
    List { items: Vec<Self> },
    Tuple { items: Vec<Self> },
}

// _prisma_value: Prisma takes a pydantic tuple as a list, converting only the top value.
#[must_use]
pub fn prisma_value(value: PrismaValue) -> PrismaValue {
    match value {
        PrismaValue::Tuple { items } | PrismaValue::List { items } => PrismaValue::List { items },
        PrismaValue::Scalar { value } => PrismaValue::Scalar { value },
    }
}

// _is_set_budget_value: only None and an empty list are unset; zero, false, "" and {} are meaningful.
pub trait BudgetLimitValue {
    fn is_set_budget_value(&self) -> bool;
}

impl BudgetLimitValue for JsonData {
    fn is_set_budget_value(&self) -> bool {
        match self {
            JsonData::Null => false,
            JsonData::Array(items) => !items.is_empty(),
            JsonData::Bool(_) | JsonData::Number(_) | JsonData::String(_) | JsonData::Object(_) => {
                true
            }
        }
    }
}

impl BudgetLimitValue for PrismaValue {
    fn is_set_budget_value(&self) -> bool {
        match self {
            PrismaValue::Scalar { value } => value.is_set_budget_value(),
            PrismaValue::List { items } => !items.is_empty(),
            PrismaValue::Tuple { .. } => true,
        }
    }
}

// _has_meaningful_budget_limit: at least one of the ten limit columns is set.
#[must_use]
pub fn has_meaningful_budget_limit<V>(values: &BTreeMap<String, V>) -> bool
where
    V: BudgetLimitValue,
{
    TEAM_MEMBER_BUDGET_LIMIT_FIELDS.iter().any(|field| {
        values
            .get(*field)
            .is_some_and(|value| value.is_set_budget_value())
    })
}
