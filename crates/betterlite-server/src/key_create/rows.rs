use std::collections::BTreeMap;

use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_repository::budget::BudgetRepository;
use betterlite_db::resource_repository::table::RowWrite;
use betterlite_redis::config_sync::table_actions::TableActions as _;
use rust_decimal::Decimal;

use super::effects::SoftBudget;
use super::error::KeyCreateError;

// LiteLLM_BudgetTable(soft_budget=..., model_max_budget=data.model_max_budget or {}), then the actor stamp
pub async fn create_soft_budget_row(
    client: Option<PrismaClient<'_>>,
    budget: SoftBudget<'_>,
) -> Result<Option<String>, KeyCreateError> {
    let Some(client) = client else {
        return Ok(None);
    };
    let mut row = BTreeMap::new();
    row.insert("soft_budget".to_owned(), amount_value(budget.soft_budget)?);
    row.insert(
        "model_max_budget".to_owned(),
        JsonData::Object(budget.model_max_budget.clone()),
    );
    if let Some(actor) = budget.created_by {
        row.insert("created_by".to_owned(), JsonData::String(actor.to_owned()));
        row.insert("updated_by".to_owned(), JsonData::String(actor.to_owned()));
    }
    let created = BudgetRepository::new(Some(client))
        .table()
        .map_err(TableError::Database)?
        .create(RowWrite(row))
        .await
        .map_err(table_failure)?;
    Ok(budget_id_of(&created))
}

fn table_failure(error: TableError) -> KeyCreateError {
    KeyCreateError::Internal {
        message: error.to_string(),
    }
}

fn amount_value(value: Decimal) -> Result<JsonData, KeyCreateError> {
    let Some(float) = value.to_f64() else {
        return Err(KeyCreateError::Internal {
            message: format!("{value} is not a double"),
        });
    };
    serde_json::Number::from_f64(float)
        .map(JsonData::Number)
        .ok_or_else(|| KeyCreateError::Internal {
            message: format!("{value} is not a finite double"),
        })
}

fn budget_id_of(row: &JsonData) -> Option<String> {
    let JsonData::Object(fields) = row else {
        return None;
    };
    let value = fields.get("budget_id")?;
    let JsonData::String(id) = value else {
        return None;
    };
    Some(id.clone())
}
