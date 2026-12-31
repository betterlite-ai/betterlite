use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_model_budgets::global_spend::ProxyBudgetRows;
use betterlite_auth::auth_model_budgets::rows::SpendReadError;
use betterlite_auth::auth_read::adapter::AuthReadAdapter;
use betterlite_auth::auth_read::repository::RepositoryTable;
use betterlite_auth::auth_read::table::{AuthReadError, AuthReadTable, AuthTable};
use betterlite_auth::auth_resource_grants::postgres::open_grant_rows;
use betterlite_auth::auth_resource_grants::rows::RowError;
use betterlite_auth::auth_tag_budgets::rows::group::ModelAccessGroupBudgetTable;
use betterlite_auth::auth_tag_budgets::rows::tag::TagBudgetTable;
use betterlite_auth::auth_tag_budgets::rows::{
    BudgetRows, ModelAccessGroupBudgetRow, TagBudgetRowsFailure,
};
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::database_failures::gate::SystemClock;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::managed_resource_rows::tag::TagTable;
use betterlite_db::postgres_store::errors::DbError as SessionFault;
use rust_decimal::Decimal;
use tokio_util::task::TaskTracker;

use super::read_context::{read_context, session_fault};

type DbClient = deadpool_postgres::Client;

// GlobalSpendFetcher outlives the pool health decision, so choose the pool on each cache miss.
pub(super) struct ProxyBudget(pub(super) RoutedStores);

#[async_trait]
impl ProxyBudgetRows for ProxyBudget {
    async fn find_proxy_budget(&self) -> Result<Option<Decimal>, SpendReadError> {
        self.0.read_target().find_proxy_budget().await
    }
}

// B740's postgres BudgetRows over one session: without a store the read fails as B740's prisma_client None does
pub(super) struct StoreRows<Table> {
    stores: Option<RoutedStores>,
    table: Table,
    adapter: AuthReadAdapter,
    deadline_seconds: f64,
    tasks: TaskTracker,
}
impl<Table: Clone + Send + Sync> StoreRows<Table> {
    #[must_use]
    pub(super) fn new(
        stores: Option<RoutedStores>,
        table: Table,
        adapter: AuthReadAdapter,
        deadline_seconds: f64,
        tasks: &TaskTracker,
    ) -> Self {
        Self {
            stores,
            table,
            adapter,
            deadline_seconds,
            tasks: tasks.clone(),
        }
    }

    async fn opened(
        &self,
    ) -> Result<AuthReadTable<RepositoryTable<DbClient, Table>, SystemClock>, TagBudgetRowsFailure>
    where
        RepositoryTable<DbClient, Table>: AuthTable,
    {
        let Some(stores) = self.stores.as_ref() else {
            return Err(no_database());
        };
        let session = stores.read_target().session().await.map_err(|error| {
            failing(AuthReadError::Lookup(DbLookupError::Database(
                session_fault(&error),
            )))
        })?;
        Ok(open_grant_rows(
            Arc::new(session),
            self.table.clone(),
            self.adapter,
            read_context(self.deadline_seconds, &self.tasks),
        ))
    }
}
#[async_trait]
impl BudgetRows<TagTable> for StoreRows<TagBudgetTable> {
    async fn by_names(&self, names: Vec<String>) -> Result<Vec<TagTable>, TagBudgetRowsFailure> {
        let rows = self.opened().await?;
        rows.by_names(names).await
    }

    async fn registry_rows(&self, take: i64) -> Result<Vec<TagTable>, TagBudgetRowsFailure> {
        let rows = self.opened().await?;
        rows.registry_rows(take).await
    }
}
#[async_trait]
impl BudgetRows<ModelAccessGroupBudgetRow> for StoreRows<ModelAccessGroupBudgetTable> {
    async fn by_names(
        &self,
        names: Vec<String>,
    ) -> Result<Vec<ModelAccessGroupBudgetRow>, TagBudgetRowsFailure> {
        let rows = self.opened().await?;
        rows.by_names(names).await
    }

    async fn registry_rows(
        &self,
        take: i64,
    ) -> Result<Vec<ModelAccessGroupBudgetRow>, TagBudgetRowsFailure> {
        let rows = self.opened().await?;
        rows.registry_rows(take).await
    }
}
#[must_use]
pub(super) fn sources(
    stores: Option<RoutedStores>,
    deadline_seconds: f64,
    tasks: &TaskTracker,
) -> (
    Arc<dyn BudgetRows<TagTable>>,
    Arc<dyn BudgetRows<ModelAccessGroupBudgetRow>>,
) {
    let tags: Arc<dyn BudgetRows<TagTable>> = Arc::new(StoreRows::new(
        stores.clone(),
        TagBudgetTable,
        AuthReadAdapter::Tag,
        deadline_seconds,
        tasks,
    ));
    let groups: Arc<dyn BudgetRows<ModelAccessGroupBudgetRow>> = Arc::new(StoreRows::new(
        stores,
        ModelAccessGroupBudgetTable,
        AuthReadAdapter::ModelAccessGroupBudget,
        deadline_seconds,
        tasks,
    ));
    (tags, groups)
}
fn failing(source: AuthReadError<RowError>) -> TagBudgetRowsFailure {
    TagBudgetRowsFailure {
        source: Box::new(source),
    }
}
fn no_database() -> TagBudgetRowsFailure {
    failing(AuthReadError::Lookup(DbLookupError::Database(
        session_fault(&SessionFault::NoDbConnected),
    )))
}
