use std::collections::BTreeMap;
use std::str::FromStr as _;
use std::sync::Arc;

use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::budget::{BudgetBinding, BudgetRepository};
use betterlite_db::resource_repository::table::{ResourceActions, RowWrite};
use betterlite_redis::config_sync::table_actions::{ConfigSyncTableActions, TableActions as _};
use rust_decimal::Decimal;
use serde_json::Number;

use crate::model_group_budget::budget::{BudgetFields, SharedBudgetWrites};
use crate::model_group_budget::errors::BudgetRouteError;

// BudgetRepository(prisma_client).table: the LiteLLM_BudgetTable actions handle_budget_for_entity writes through.
pub struct PostgresSharedBudgets {
    store: Arc<PostgresStore>,
    availability: Availability,
}

impl PostgresSharedBudgets {
    #[must_use]
    pub fn new(store: Arc<PostgresStore>) -> Self {
        Self {
            store,
            availability: Availability::default(),
        }
    }

    fn table(
        &self,
    ) -> Result<ConfigSyncTableActions<ResourceActions<'_, BudgetBinding>>, BudgetRouteError> {
        let client = PrismaClient {
            writer: self.store.as_ref(),
            reader: self.store.as_ref(),
            availability: &self.availability,
        };
        let repository = BudgetRepository::new(Some(client));
        let table = repository.table().map_err(TableError::Database)?;
        Ok(table)
    }
}

impl SharedBudgetWrites for PostgresSharedBudgets {
    // create: the supplied budget fields plus the acting user, with budget_id left to the database default.
    async fn create_budget(
        &self,
        fields: &BudgetFields,
        actor: &str,
    ) -> Result<String, BudgetRouteError> {
        let table = self.table()?;
        let mut row = BTreeMap::new();
        row.insert("created_by".to_owned(), JsonData::String(actor.to_owned()));
        row.insert("updated_by".to_owned(), JsonData::String(actor.to_owned()));
        insert_budget_fields(&mut row, fields)?;
        let created = table.create(RowWrite(row)).await?;
        budget_id_of(created)
    }

    // update: model_dump(exclude_unset=True) plus updated_by and, when the duration changed, the recomputed reset.
    async fn update_budget(
        &self,
        budget_id: &str,
        fields: &BudgetFields,
        reset_at: Option<&str>,
        actor: &str,
    ) -> Result<(), BudgetRouteError> {
        let table = self.table()?;
        let mut row = BTreeMap::new();
        row.insert(
            "budget_id".to_owned(),
            JsonData::String(budget_id.to_owned()),
        );
        row.insert("updated_by".to_owned(), JsonData::String(actor.to_owned()));
        insert_budget_fields(&mut row, fields)?;
        if let Some(reset) = reset_at {
            row.insert(
                "budget_reset_at".to_owned(),
                JsonData::String(reset.to_owned()),
            );
        }
        let updated = table.update(RowWrite(row), budget_id.to_owned()).await?;
        match updated {
            Some(_stored) => Ok(()),
            None => Err(BudgetRouteError::MissingBudgetRow),
        }
    }
}

fn insert_budget_fields(
    row: &mut BTreeMap<String, JsonData>,
    fields: &BudgetFields,
) -> Result<(), BudgetRouteError> {
    if let Some(max_budget) = fields.max_budget {
        row.insert("max_budget".to_owned(), money(max_budget)?);
    }
    if let Some(soft_budget) = fields.soft_budget {
        row.insert("soft_budget".to_owned(), money(soft_budget)?);
    }
    if let Some(duration) = &fields.budget_duration {
        row.insert(
            "budget_duration".to_owned(),
            JsonData::String(duration.clone()),
        );
    }
    Ok(())
}

// the workspace Decimal goes to the numeric column as its exact JSON text
fn money(value: Decimal) -> Result<JsonData, BudgetRouteError> {
    let text = value.normalize().to_string();
    let number = Number::from_str(&text).map_err(|_error| BudgetRouteError::Unrepresentable)?;
    Ok(JsonData::Number(number))
}

fn budget_id_of(row: JsonData) -> Result<String, BudgetRouteError> {
    match row {
        JsonData::Object(mut fields) => match fields.remove("budget_id") {
            Some(JsonData::String(budget_id)) => Ok(budget_id),
            None
            | Some(
                JsonData::Null
                | JsonData::Bool(_)
                | JsonData::Number(_)
                | JsonData::Array(_)
                | JsonData::Object(_),
            ) => Err(BudgetRouteError::MissingBudgetRow),
        },
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::String(_)
        | JsonData::Array(_) => Err(BudgetRouteError::MissingBudgetRow),
    }
}
