use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_db::key_user_writes::json_text::{SerdeJsonEncoder, jsonify_object};
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_management::key_policy_fields::{microsecond_precision, zulu_datetime};
use betterlite_server_management::proxy_request_contracts::budget::BudgetNewRequest;
use serde_json::Number;

use crate::budget_api::service::BudgetContext;
use crate::budget_api::values::{BudgetResetClock, ValuesMode};
use crate::member_budget_patch::error::MemberBudgetError;
use crate::member_budget_patch::patch::money_value;
use crate::member_budget_patch::ports::BudgetTable;

// LiteLLM_BudgetTable.model_fields: the user-settable budget columns an entity request may carry.
pub const BUDGET_FIELD_NAMES: [&str; 12] = [
    "budget_id",
    "soft_budget",
    "max_budget",
    "max_parallel_requests",
    "tpm_limit",
    "rpm_limit",
    "tpd_limit",
    "model_max_budget",
    "budget_duration",
    "allowed_models",
    "temp_budget_increase",
    "temp_budget_expiry",
];

// The budget surface of an entity request: a model dump (nulls dropped) or a supplied mapping (nulls kept).
pub struct EntityBudgetData {
    pub budget_id: Option<String>,
    pub fields: BTreeMap<String, JsonData>,
}

impl EntityBudgetData {
    // data.model_dump(exclude_none=True): budget_id is an attribute, and only non-null fields remain.
    #[must_use]
    pub fn from_model(dumped: BTreeMap<String, JsonData>) -> Self {
        let budget_id = match dumped.get("budget_id") {
            Some(JsonData::String(budget_id)) => Some(budget_id.clone()),
            Some(
                JsonData::Null
                | JsonData::Bool(_)
                | JsonData::Number(_)
                | JsonData::Array(_)
                | JsonData::Object(_),
            )
            | None => None,
        };
        let fields = dumped
            .into_iter()
            .filter(|(name, value)| {
                BUDGET_FIELD_NAMES.contains(&name.as_str()) && !matches!(value, JsonData::Null)
            })
            .collect();
        Self { budget_id, fields }
    }

    // A mapping has no budget_id attribute, and every allowlisted key it carries counts, nulls included.
    #[must_use]
    pub fn from_mapping(mapping: BTreeMap<String, JsonData>) -> Self {
        let fields = mapping
            .into_iter()
            .filter(|(name, _)| BUDGET_FIELD_NAMES.contains(&name.as_str()))
            .collect();
        Self {
            budget_id: None,
            fields,
        }
    }
}

pub struct EntityBudgetContext<'table, 'context, 'clock> {
    pub table: &'table dyn BudgetTable,
    pub budget: &'table BudgetContext<'context>,
    pub clock: &'table BudgetResetClock<'clock>,
    pub budget_duration_cleared: bool,
}

fn limit_values(budget: &LiteLLMBudgetTable) -> BTreeMap<String, JsonData> {
    let mut values = BTreeMap::new();
    if let Some(budget_id) = &budget.budget_id {
        values.insert("budget_id".to_owned(), JsonData::String(budget_id.clone()));
    }
    if let Some(amount) = budget.soft_budget {
        values.insert("soft_budget".to_owned(), money_value(Amount(amount)));
    }
    if let Some(amount) = budget.max_budget {
        values.insert("max_budget".to_owned(), money_value(Amount(amount)));
    }
    if let Some(limit) = budget.max_parallel_requests {
        values.insert(
            "max_parallel_requests".to_owned(),
            JsonData::Number(Number::from(limit)),
        );
    }
    if let Some(limit) = budget.tpm_limit {
        values.insert(
            "tpm_limit".to_owned(),
            JsonData::Number(Number::from(limit)),
        );
    }
    if let Some(limit) = budget.rpm_limit {
        values.insert(
            "rpm_limit".to_owned(),
            JsonData::Number(Number::from(limit)),
        );
    }
    if let Some(limit) = budget.tpd_limit {
        values.insert(
            "tpd_limit".to_owned(),
            JsonData::Number(Number::from(limit)),
        );
    }
    values
}

// The window and allowances the entity model also dumps; a null column is left out, as exclude_none does.
fn member_values(budget: &LiteLLMBudgetTable) -> BTreeMap<String, JsonData> {
    [
        (
            "model_max_budget",
            budget.model_max_budget.clone().map(JsonData::Object),
        ),
        (
            "budget_duration",
            budget.budget_duration.clone().map(JsonData::String),
        ),
        (
            "allowed_models",
            budget.allowed_models.as_ref().map(|models| {
                JsonData::Array(models.iter().cloned().map(JsonData::String).collect())
            }),
        ),
        (
            "temp_budget_increase",
            budget
                .temp_budget_increase
                .map(|amount| money_value(Amount(amount))),
        ),
        (
            "temp_budget_expiry",
            budget.temp_budget_expiry.map(|timestamp| {
                JsonData::String(zulu_datetime(microsecond_precision(timestamp.utc())))
            }),
        ),
    ]
    .into_iter()
    .filter_map(|(name, column)| column.map(|value| (name.to_owned(), value)))
    .collect()
}

// budget_row.model_dump(exclude_none=True) for the LiteLLM_BudgetTable validation model.
fn budget_table_values(budget: &LiteLLMBudgetTable) -> BTreeMap<String, JsonData> {
    let mut values = limit_values(budget);
    values.extend(member_values(budget));
    values
}

// Case 1: no existing id. An explicit budget_id wins, then nonempty data is validated and created directly.
async fn create_entity_budget(
    fields: &BTreeMap<String, JsonData>,
    data_budget_id: Option<String>,
    context: &EntityBudgetContext<'_, '_, '_>,
) -> Result<Option<String>, MemberBudgetError> {
    if let Some(budget_id) = data_budget_id {
        return Ok(Some(budget_id));
    }
    if fields.is_empty() {
        return Ok(None);
    }
    let value = serde_json::to_value(JsonData::Object(fields.clone()))
        .map_err(MemberBudgetError::Encode)?;
    let budget: LiteLLMBudgetTable =
        serde_json::from_value(value).map_err(MemberBudgetError::InvalidBudget)?;
    let mut payload = jsonify_object(&budget_table_values(&budget), &SerdeJsonEncoder);
    let actor = context.budget.caller.actor().to_owned();
    payload.insert("created_by".to_owned(), JsonData::String(actor.clone()));
    payload.insert("updated_by".to_owned(), JsonData::String(actor));
    let created = context.table.create(payload).await?;
    Ok(Some(created.budget_id))
}

// Case 2: an existing id. Nonempty fields update that budget through B829, then the id to keep is chosen.
async fn update_entity_budget(
    fields: &BTreeMap<String, JsonData>,
    data_budget_id: Option<String>,
    existing_budget_id: &str,
    context: &EntityBudgetContext<'_, '_, '_>,
) -> Result<String, MemberBudgetError> {
    if !fields.is_empty() {
        let mut document = fields.clone();
        // LiteLLM passes budget_id once; a data budget_id in the fields must not become a second keyword.
        document.insert(
            "budget_id".to_owned(),
            JsonData::String(existing_budget_id.to_owned()),
        );
        let value =
            serde_json::to_value(JsonData::Object(document)).map_err(MemberBudgetError::Encode)?;
        let request = BudgetNewRequest::from_value(&value)?;
        context
            .budget
            .write(ValuesMode::Update, request, context.clock)
            .await?;
    }
    if let Some(budget_id) = data_budget_id
        && budget_id != existing_budget_id
    {
        return Ok(budget_id);
    }
    Ok(existing_budget_id.to_owned())
}

// handle_budget_for_entity: the budget an organization, tag or other entity should link to.
pub async fn handle_budget_for_entity(
    data: &EntityBudgetData,
    existing_budget_id: Option<&str>,
    context: &EntityBudgetContext<'_, '_, '_>,
) -> Result<Option<String>, MemberBudgetError> {
    let mut fields = data.fields.clone();
    if existing_budget_id.is_some()
        && context.budget_duration_cleared
        && !fields.contains_key("budget_duration")
    {
        fields.insert("budget_duration".to_owned(), JsonData::Null);
    }
    match existing_budget_id {
        Some(linked_id) => {
            update_entity_budget(&fields, data.budget_id.clone(), linked_id, context)
                .await
                .map(Some)
        }
        None => create_entity_budget(&fields, data.budget_id.clone(), context).await,
    }
}
