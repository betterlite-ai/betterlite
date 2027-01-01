use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_read::table::AuthReadError;
use betterlite_auth::membership_load::error::{MembershipLoadError, MembershipReadFailure};
use betterlite_auth::membership_load::rows::{
    MembershipFilter, MembershipRowError, MembershipRows, listed,
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::rows::RowCodec as _;
use betterlite_db::resource_rows::model::ProxyModelTable;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::resource_rows::project::ProjectTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_db::user_repository::tables::{ORGANIZATION_TABLE, PROJECT_TABLE, StoredTable};
use betterlite_db::user_repository::{RowDecodeError, StoredRepository};
use betterlite_models::decisions::Json;
use betterlite_server_management::member_router_writes::MemberAutoRouterWrite;
use betterlite_server_management::member_router_writes::dependencies::DependencyObjectRows;
use betterlite_server_management::member_router_writes::error::{
    MemberRouterError, ObjectReadError,
};
use betterlite_server_management::model_capability_slot::member::{Catalog, MemberWrite};
use betterlite_server_management::model_capability_slot::postgres::Pinned;
use betterlite_server_management::model_capability_slot::{
    Mutation, SlotBackend, SlotError, SlotTransaction as _, coordinate,
};
use betterlite_server_management::model_team_assignment::delete::CONFIG_OBJECT_TYPE;
use betterlite_server_management::model_team_assignment::types::ConfigChangePublisher as _;
use deadpool_postgres::{Client as PooledClient, GenericClient};
use tokio::time::timeout;

use super::member_write::{Approved, Fields, Members};
use crate::state::health::lookup::tracked_lookup;

struct Pending(Option<PooledClient>);

impl Drop for Pending {
    fn drop(&mut self) {
        // Cancelling the future alone would return a connection with a running query to the pool.
        if let Some(client) = self.0.take() {
            drop(PooledClient::take(client));
        }
    }
}

impl Members<'_> {
    pub(super) async fn initial_check(
        &self,
        actor: &UserAPIKeyAuth,
        team: &LiteLLMTeamTable,
        fields: &Fields,
    ) -> Result<MemberAutoRouterWrite, MemberRouterError> {
        let read = async {
            let client = self.store.session().await.map_err(|error| {
                let failure = MembershipReadFailure::Access(Box::new(error));
                MemberRouterError::MembershipRead(MembershipLoadError::from(failure))
            })?;
            let mut pending = Pending(None);
            let session = pending.0.insert(client);
            let result = self.verify(actor, team, fields, &Rows(&*session)).await;
            drop(pending.0.take());
            result
        };
        tracked_lookup(&self.reads, "member_router_dependencies", read)
            .await
            .map_err(|error| {
                let source = AuthReadError::Lookup(DbLookupError::Deadline(error));
                let failure = MembershipReadFailure::Table {
                    source: Box::new(source),
                };
                MemberRouterError::MembershipRead(MembershipLoadError::from(failure))
            })?
    }
}

// Borrow the writer session for initial checks and the pinned transaction for locked checks.
pub(super) struct Rows<'db, Client>(pub &'db Client);

#[async_trait]
impl<Client: GenericClient + Sync> DependencyObjectRows for Rows<'_, Client> {
    async fn team_membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, MembershipLoadError> {
        let filter = MembershipFilter {
            user_id: user_id.to_owned(),
            team_id: team_id.to_owned(),
        };
        let query = listed(Some(&filter), &Some(1), true);
        let failure = |error: DbError<MembershipRowError>| MembershipReadFailure::Table {
            source: Box::new(AuthReadError::Repository(error)),
        };
        let record = self
            .0
            .query_opt(query.sql, &query.parameters)
            .await
            .map_err(|driver| failure(backend(driver)))?;
        let Some(row) = record else {
            return Ok(None);
        };
        Ok(MembershipRows
            .decode(&row)
            .map_err(|source| failure(DbError::InvalidRecord { source }))?)
    }

    async fn organization(
        &self,
        organization_id: &str,
    ) -> Result<Option<OrganizationTable>, ObjectReadError> {
        self.parent(ORGANIZATION_TABLE, organization_id)
            .await
            .map_err(|error| ObjectReadError::Organization(Box::new(error)))
    }

    async fn project(&self, project_id: &str) -> Result<Option<ProjectTable>, ObjectReadError> {
        self.parent(PROJECT_TABLE, project_id)
            .await
            .map_err(|error| ObjectReadError::Project(Box::new(error)))
    }
}

impl<Client: GenericClient + Sync> Rows<'_, Client> {
    async fn parent<Model>(
        &self,
        table: StoredTable<Model>,
        id: &str,
    ) -> Result<Option<Model>, DbError<RowDecodeError>> {
        let rows = StoredRepository {
            db: Some(self.0),
            table,
        };
        rows.find_by_id(id).await
    }
}

#[async_trait]
impl SlotBackend for Approved<'_> {
    async fn transact(
        &self,
        member: &MemberWrite<'_>,
        mutation: &Mutation<'_>,
    ) -> Result<ProxyModelTable, SlotError> {
        let row = timeout(Duration::from_secs(30), self.write(member, mutation)).await??;
        self.inputs.publisher.publish(CONFIG_OBJECT_TYPE).await?;
        Ok(row)
    }
}

impl Approved<'_> {
    fn reserve_names(&self, member: &MemberWrite<'_>) -> Result<Catalog, SlotError> {
        let mut catalog = Catalog {
            models: Vec::new(),
            router_aliases: Vec::new(),
            global_aliases: Vec::new(),
        };
        if member.model_id.is_none() {
            let (ports, router) = self
                .inputs
                .runtime()
                .map_err(|error| self.inputs.slot_error(error))?;
            let configured = router.catalog_snapshot();
            catalog.models.extend(
                configured
                    .models
                    .iter()
                    .filter(|model| model.model_info.get("db_model") != Some(&Json::Bool(true)))
                    .map(|model| (model.model_name.clone(), model.model_info.clone())),
            );
            catalog
                .router_aliases
                .extend(router.indexes_snapshot().aliases.keys().cloned());
            catalog
                .global_aliases
                .extend(ports.collaborators.global_model_aliases.keys().cloned());
        }
        Ok(catalog)
    }

    async fn write(
        &self,
        member: &MemberWrite<'_>,
        mutation: &Mutation<'_>,
    ) -> Result<ProxyModelTable, SlotError> {
        let mut connection = self.inputs.store.session().await?;
        let transaction = connection.transaction().await.map_err(backend)?;
        transaction
            .batch_execute("SET LOCAL statement_timeout = '30s'")
            .await
            .map_err(backend)?;
        let pinned = Pinned {
            transaction: &transaction,
        };

        // Take the reentrant lock before reading names so a waiting create sees catalog changes.
        if member.model_id.is_none() {
            pinned.advisory_lock().await?;
        }
        let catalog = self.reserve_names(member)?;
        let rows = Rows(&transaction);
        let policy = Approved {
            inputs: self.inputs,
            decision: Arc::clone(&self.decision),
            rows: Some(&rows),
        };
        let scoped = MemberWrite {
            policy: &policy,
            catalog: Some(&catalog),
            ..*member
        };
        let row = coordinate(&pinned, &scoped, mutation).await?;
        transaction.commit().await.map_err(backend)?;
        Ok(row)
    }
}
