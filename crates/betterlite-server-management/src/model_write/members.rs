use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::team_budget_admission::TeamAdmission;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_rows::model::ProxyModelTable;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::team_access::caller::TeamCaller;
use deadpool_postgres::Transaction;
use tokio::time::timeout;

use self::objects::Objects;
use super::Service;
use super::error::Failure;
use crate::member_router_writes::dependencies::{
    DependencyObjectRows, MemberCatalog, MemberRouterServices,
};
use crate::member_router_writes::error::MemberRouterError;
use crate::member_router_writes::{
    MemberAutoRouterWrite, MemberRouterWriteRequest, authorize_member_router_write,
};
use crate::model_capability_slot::member::{Catalog, MemberPolicy, MemberWrite as SlotWrite};
use crate::model_capability_slot::postgres::{Pinned, PostgresSlot};
use crate::model_capability_slot::{Mutation, SlotError, SlotTransaction, coordinate};
use crate::model_team_assignment::delete::CONFIG_OBJECT_TYPE;
use crate::model_team_assignment::store::RedisConfigChangePublisher;
use crate::model_team_assignment::types::{ConfigChangePublisher as _, PreparedUpdate};
use crate::model_write_fields::error::MemberCallError;
use crate::model_write_fields::member::{MemberRouterWrite, MemberWrite};

pub(super) mod objects;

#[derive(Clone, Copy)]
pub struct Members<'request> {
    pub actor: &'request UserAPIKeyAuth,
    pub catalog: &'request MemberCatalog<'request>,
    pub admission: &'request TeamAdmission<'request>,
    pub lookup: Option<&'request TeamLookup>,
    pub cipher: &'request DbCipher,
    pub store: &'request PostgresStore,
}

pub struct MemberEdit<'request> {
    inputs: Members<'request>,
    team_id: String,
    updated_at: Option<Timestamp>,
    public_name: String,
    patch: JsonObject,
    existing: JsonObject,
}

#[async_trait]
impl<'request> MemberRouterWrite for Members<'request> {
    type Stored = JsonObject;
    type Patch = JsonObject;
    type Grant = MemberEdit<'request>;
    type Refusal = MemberRouterError;

    async fn authorize(
        &self,
        _caller: &TeamCaller,
        team: &LiteLLMTeamTable,
        write: MemberWrite<'_, JsonObject, JsonObject>,
    ) -> Result<Self::Grant, MemberRouterError> {
        let MemberWrite::Update { patch, existing } = write else {
            return Err(MemberRouterError::ForbiddenFields);
        };
        let connection = self.store.session().await.map_err(|error| {
            tracing::error!("Member model authorization failed: {error}");
            MemberRouterError::NoDatabase
        })?;
        let grant = self
            .verify(team, patch, existing, &Objects(&connection))
            .await?;
        Ok(MemberEdit {
            inputs: *self,
            team_id: grant.team_id,
            updated_at: grant.updated_at,
            public_name: grant.public_name,
            patch: patch.clone(),
            existing: existing.clone(),
        })
    }
}

impl Members<'_> {
    async fn verify(
        &self,
        team: &LiteLLMTeamTable,
        patch: &JsonObject,
        existing: &JsonObject,
        objects: &dyn DependencyObjectRows,
    ) -> Result<MemberAutoRouterWrite, MemberRouterError> {
        let services = MemberRouterServices {
            objects: Some(objects),
            admission: self.admission,
            lookup: self.lookup,
            cipher: self.cipher,
            catalog: MemberCatalog {
                catalog: self.catalog.catalog,
                model_group_alias: self.catalog.model_group_alias,
                routing_groups: self.catalog.routing_groups,
                inferred_provider: self.catalog.inferred_provider,
            },
        };
        authorize_member_router_write(
            self.actor,
            team,
            &MemberRouterWriteRequest::Update { patch, existing },
            &services,
        )
        .await
    }
}

struct Recheck<'check, 'db> {
    edit: &'check MemberEdit<'check>,
    transaction: &'check Transaction<'db>,
    denial: &'check Mutex<Option<MemberRouterError>>,
}

#[async_trait]
impl MemberPolicy for Recheck<'_, '_> {
    async fn authorize_team(&self, team: &LiteLLMTeamTable) -> Result<(), SlotError> {
        if team.fields.base.blocked || team.fields.base.team_id != self.edit.team_id {
            return Err(SlotError::Unavailable);
        }
        Ok(())
    }

    async fn authorize_dependencies(
        &self,
        _transaction: &dyn SlotTransaction,
        team: &LiteLLMTeamTable,
    ) -> Result<(), SlotError> {
        // Re-run the complete member policy on the locked team, including its roster and grants.
        let edit = self.edit;
        edit.inputs
            .verify(
                team,
                &edit.patch,
                &edit.existing,
                &Objects(self.transaction),
            )
            .await
            .map_err(|error| {
                // SlotError cannot carry the model access exception's type and parameter.
                if matches!(error, MemberRouterError::Denied(_)) {
                    *self.denial.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
                    return SlotError::Unavailable;
                }
                SlotError::Refused {
                    status: error
                        .rejection()
                        .map_or(400, |refusal| refusal.status.as_u16()),
                    message: error.to_string(),
                }
            })?;
        Ok(())
    }
}

impl MemberEdit<'_> {
    pub(super) async fn commit<Cache>(
        &self,
        service: &Service<'_, Cache>,
        id: &str,
        update: &PreparedUpdate,
        actor: &str,
    ) -> Result<ProxyModelTable, Failure>
    where
        Cache: Sync,
    {
        let publisher = RedisConfigChangePublisher {
            cache: service.redis,
        };
        let slot = PostgresSlot {
            store: self.inputs.store,
            publisher: &publisher,
        };
        let mutation = Mutation::Update {
            model_id: id,
            update,
            updated_by: Some(actor),
            updated_at: None,
        };
        let row = timeout(
            Duration::from_secs(30),
            self.locked(&slot, &mutation, id, actor),
        )
        .await
        .map_err(SlotError::Timeout)??;
        publisher.publish(CONFIG_OBJECT_TYPE).await?;
        Ok(row)
    }

    async fn locked(
        &self,
        slot: &PostgresSlot<'_>,
        mutation: &Mutation<'_>,
        id: &str,
        actor: &str,
    ) -> Result<ProxyModelTable, Failure> {
        let mut connection = slot.store.session().await?;
        let transaction = connection.transaction().await.map_err(backend)?;
        transaction
            .batch_execute("SET LOCAL statement_timeout = '30s'")
            .await
            .map_err(backend)?;
        // The catalog's name lists are consulted only for creates. Updates always lock the requested id.
        let catalog = Catalog {
            models: Vec::new(),
            router_aliases: Vec::new(),
            global_aliases: Vec::new(),
        };
        let denial = Mutex::new(None);
        let policy = Recheck {
            edit: self,
            transaction: &transaction,
            denial: &denial,
        };
        let member = SlotWrite {
            backend: slot,
            policy: &policy,
            catalog: Some(&catalog),
            team_id: &self.team_id,
            actor_id: Some(actor),
            model_id: Some(id),
            updated_at: self.updated_at.as_ref(),
            public_name: &self.public_name,
        };
        let pinned = Pinned {
            transaction: &transaction,
        };
        let outcome = coordinate(&pinned, &member, mutation).await;
        if let Some(error) = denial.into_inner().unwrap_or_else(PoisonError::into_inner) {
            return Err(Failure::Member(MemberCallError::Refused(error)));
        }
        let row = outcome?;
        transaction.commit().await.map_err(backend)?;
        Ok(row)
    }
}
