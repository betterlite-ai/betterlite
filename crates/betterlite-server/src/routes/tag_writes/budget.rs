use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::budget::BudgetRepository;
use betterlite_db::resource_repository::table::{KeyFilter, RowWrite};
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_redis::config_sync::table_actions::TableActions as _;
use betterlite_server_management::tag_writes::error::TagWriteError;
use betterlite_server_management::tag_writes::ports::BudgetHandoff;
use betterlite_server_management::tag_writes::records::TagRequest;
use betterlite_server_spend::budget_api::caller::Caller;
use betterlite_server_spend::budget_api::error::BudgetApiError;
use betterlite_server_spend::budget_api::service::BudgetContext;
use betterlite_server_spend::budget_api::store::BudgetStore;
use betterlite_server_spend::budget_api::values::BudgetResetClock;
use betterlite_server_spend::member_budget_patch::entity::{
    EntityBudgetContext, EntityBudgetData, handle_budget_for_entity,
};
use betterlite_server_spend::member_budget_patch::error::MemberBudgetError;
use betterlite_server_spend::member_budget_patch::ports::BudgetTable;
use betterlite_server_spend::member_budget_patch::record::BudgetRecord;

// _PrismaBudgetTable over B725: handle_budget_for_entity writes the tag's budget through the repository actions.
pub(crate) struct TagBudgetTable {
    store: Option<Arc<PostgresStore>>,
    availability: Availability,
}

impl TagBudgetTable {
    pub(crate) fn new(store: Option<Arc<PostgresStore>>) -> Self {
        Self {
            store,
            availability: Availability::default(),
        }
    }

    fn client(&self) -> Result<PrismaClient<'_>, MemberBudgetError> {
        let Some(store) = self.store.as_deref() else {
            return Err(MemberBudgetError::Access(DbError::NoDbConnected));
        };
        Ok(PrismaClient {
            writer: store,
            reader: store,
            availability: &self.availability,
        })
    }
}

#[async_trait]
impl BudgetTable for TagBudgetTable {
    async fn find_unique(
        &self,
        budget_id: &str,
    ) -> Result<Option<BudgetRecord>, MemberBudgetError> {
        let repository = BudgetRepository::new(Some(self.client()?));
        let table = repository.table().map_err(MemberBudgetError::Access)?;
        let rows = table
            .actions
            .find::<BudgetRecord>(KeyFilter::Equal(budget_id))
            .await
            .map_err(MemberBudgetError::Table)?;
        Ok(rows.into_iter().next())
    }

    async fn create(
        &self,
        data: BTreeMap<String, JsonData>,
    ) -> Result<BudgetRecord, MemberBudgetError> {
        let repository = BudgetRepository::new(Some(self.client()?));
        let table = repository.table().map_err(MemberBudgetError::Access)?;
        let row = table
            .create(RowWrite(data))
            .await
            .map_err(MemberBudgetError::Table)?;
        let text = serde_json::to_string(&row).map_err(MemberBudgetError::Encode)?;
        serde_json::from_str(&text).map_err(MemberBudgetError::Decode)
    }

    async fn update(
        &self,
        budget_id: &str,
        data: BTreeMap<String, JsonData>,
    ) -> Result<(), MemberBudgetError> {
        let repository = BudgetRepository::new(Some(self.client()?));
        let table = repository.table().map_err(MemberBudgetError::Access)?;
        let updated = table
            .update(RowWrite(data), budget_id.to_owned())
            .await
            .map_err(MemberBudgetError::Table)?;
        if updated.is_none() {
            return Err(MemberBudgetError::MissingRow);
        }
        Ok(())
    }
}

// handle_budget_for_entity over B862's helper, the caller's actor and the configured reset settings.
pub(crate) struct SpendBudgetHandoff<'shared> {
    pub(crate) budgets: Option<&'shared dyn BudgetStore>,
    pub(crate) table: &'shared TagBudgetTable,
    pub(crate) caller: &'shared Caller,
    pub(crate) clock: BudgetResetClock<'shared>,
}

#[async_trait]
impl BudgetHandoff for SpendBudgetHandoff<'_> {
    async fn budget_for_tag(
        &self,
        request: &TagRequest,
        existing_budget_id: Option<&str>,
        budget_duration_cleared: bool,
    ) -> Result<Option<String>, TagWriteError> {
        let data = EntityBudgetData::from_model(request.model_dump());
        let budget = BudgetContext {
            store: self.budgets,
            caller: self.caller,
        };
        let context = EntityBudgetContext {
            table: self.table,
            budget: &budget,
            clock: &self.clock,
            budget_duration_cleared,
        };
        handle_budget_for_entity(&data, existing_budget_id, &context)
            .await
            .map_err(budget_error)
    }
}

// A rejected budget rethrows as update_budget's "400: {'error': ...}", the text new_tag's catch produces.
fn budget_error(source: MemberBudgetError) -> TagWriteError {
    let detail = match source {
        MemberBudgetError::Budget(BudgetApiError::BadRequest { detail }) => {
            format!("400: {{'error': '{detail}'}}")
        }
        MemberBudgetError::Budget(BudgetApiError::DbNotConnected { status }) => format!(
            "{}: {{'error': '{}'}}",
            status.as_u16(),
            CommonProxyErrors::DbNotConnectedError.as_str()
        ),
        other @ MemberBudgetError::Access(_)
        | other @ MemberBudgetError::Table(_)
        | other @ MemberBudgetError::Query(_)
        | other @ MemberBudgetError::Decode(_)
        | other @ MemberBudgetError::Encode(_)
        | other @ MemberBudgetError::MissingRow
        | other @ MemberBudgetError::Reset(_)
        | other @ MemberBudgetError::InvalidBudget(_)
        | other @ MemberBudgetError::Field { .. }
        | other @ MemberBudgetError::Budget(_)
        | other @ MemberBudgetError::Contract(_) => other.to_string(),
    };
    TagWriteError { detail }
}
