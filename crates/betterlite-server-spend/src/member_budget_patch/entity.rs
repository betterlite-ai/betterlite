use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_db::key_user_writes::json_text::{SerdeJsonEncoder, jsonify_object};
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_management::proxy_request_contracts::budget::BudgetNewRequest;

use crate::budget_api::service::BudgetContext;
use crate::budget_api::values::{BudgetResetClock, ValuesMode};
use crate::member_budget_patch::error::MemberBudgetError;
use crate::member_budget_patch::patch::{integer_value, list_value, money_value, timestamp_value};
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

fn known_field(name: &str) -> bool {
    BUDGET_FIELD_NAMES.contains(&name)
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
            .filter(|(name, value)| known_field(name) && !matches!(value, JsonData::Null))
            .collect();
        Self { budget_id, fields }
    }

    // A mapping has no budget_id attribute, and every allowlisted key it carries counts, nulls included.
    #[must_use]
    pub fn from_mapping(mapping: BTreeMap<String, JsonData>) -> Self {
        let fields = mapping
            .into_iter()
            .filter(|(name, _)| known_field(name))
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
        values.insert("max_parallel_requests".to_owned(), integer_value(limit));
    }
    if let Some(limit) = budget.tpm_limit {
        values.insert("tpm_limit".to_owned(), integer_value(limit));
    }
    if let Some(limit) = budget.rpm_limit {
        values.insert("rpm_limit".to_owned(), integer_value(limit));
    }
    if let Some(limit) = budget.tpd_limit {
        values.insert("tpd_limit".to_owned(), integer_value(limit));
    }
    values
}

fn member_values(budget: &LiteLLMBudgetTable) -> BTreeMap<String, JsonData> {
    let mut values = BTreeMap::new();
    if let Some(models) = &budget.model_max_budget {
        values.insert(
            "model_max_budget".to_owned(),
            JsonData::Object(models.clone()),
        );
    }
    if let Some(duration) = &budget.budget_duration {
        values.insert(
            "budget_duration".to_owned(),
            JsonData::String(duration.clone()),
        );
    }
    if let Some(models) = &budget.allowed_models {
        values.insert("allowed_models".to_owned(), list_value(models));
    }
    if let Some(amount) = budget.temp_budget_increase {
        values.insert(
            "temp_budget_increase".to_owned(),
            money_value(Amount(amount)),
        );
    }
    if let Some(timestamp) = budget.temp_budget_expiry {
        values.insert("temp_budget_expiry".to_owned(), timestamp_value(timestamp));
    }
    values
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
) -> Result<Option<String>, MemberBudgetError> {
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
        return Ok(Some(budget_id));
    }
    Ok(Some(existing_budget_id.to_owned()))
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
        Some(existing_budget_id) => {
            update_entity_budget(&fields, data.budget_id.clone(), existing_budget_id, context).await
        }
        None => create_entity_budget(&fields, data.budget_id.clone(), context).await,
    }
}
